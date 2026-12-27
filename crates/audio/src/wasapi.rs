//! WASAPI process-loopback capture thread (see crate docs for sources).

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
    IAudioClient, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IAgileObject};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, Interface, Ref, w};
use windows_core::implement;

use crate::packetizer::{CHANNELS, Packet, Packetizer, SAMPLE_RATE};
use crate::{AudioError, Result};

/// Capture-thread wake interval when no data arrives; bounds stop latency
/// and the granularity of [`AudioSink::idle`] calls.
const IDLE_WAKE_MS: u32 = 5;
const ACTIVATION_TIMEOUT_MS: u32 = 5_000;
/// Shared-mode buffer: large enough to survive a stalled consumer; capture
/// latency is set by the engine period (event per period), not by this.
const BUFFER_DURATION_HNS: i64 = 500_000; // 50 ms

/// Host time in µs on the QPC clock (same clock as the video timestamps:
/// QPC ticks × 10⁶ / frequency).
pub fn host_time_us() -> u64 {
    let (mut t, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (t as i128 * 1_000_000 / f.max(1) as i128) as u64
}

/// Receives captured audio on the capture thread. Closures
/// `FnMut(&[i16], u64)` implement it (with a no-op `idle`).
pub trait AudioSink: Send + 'static {
    /// Interleaved 48 kHz stereo s16 samples; `timestamp_us` is the host time
    /// (µs, QPC clock) of the first sample.
    fn data(&mut self, samples: &[i16], timestamp_us: u64);
    /// Called after every wake of the capture thread (at least every few ms,
    /// also when nothing was captured) with the current host time.
    fn idle(&mut self, _now_us: u64) {}
}

impl<F: FnMut(&[i16], u64) + Send + 'static> AudioSink for F {
    fn data(&mut self, samples: &[i16], timestamp_us: u64) {
        self(samples, timestamp_us)
    }
}

/// Counters of the WASAPI side (buffers as delivered by GetBuffer).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CaptureStats {
    pub buffers: u64,
    pub frames: u64,
    pub silent_buffers: u64,
    pub discontinuities: u64,
    pub timestamp_errors: u64,
    pub max_buffer_frames: u64,
}

#[derive(Default)]
struct Counters {
    buffers: AtomicU64,
    frames: AtomicU64,
    silent_buffers: AtomicU64,
    discontinuities: AtomicU64,
    timestamp_errors: AtomicU64,
    max_buffer_frames: AtomicU64,
}

/// Which audio a process-loopback capture records. Both modes are
/// `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS.ProcessLoopbackMode` values (Windows SDK
/// audioclientactivationparams.h; Microsoft Learn "AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackTarget {
    /// Audio rendered by this process and its descendants (a game).
    ProcessTree(u32),
    /// All audio rendered on the system except by this process tree (the whole
    /// desktop; pass the host's own PID so nothing it plays is echoed).
    AllExcept(u32),
}

/// A running process-loopback capture. Stops (and joins its thread) on
/// [`AudioCapture::stop`] or drop.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
    counters: Arc<Counters>,
}

impl AudioCapture {
    /// Starts capturing the audio rendered by process `pid` and all its
    /// descendants. Returns once the stream is running (or with the
    /// activation/initialisation error).
    pub fn start(pid: u32, sink: impl AudioSink) -> Result<Self> {
        Self::start_target(LoopbackTarget::ProcessTree(pid), sink)
    }

    /// Like [`AudioCapture::start`] for any [`LoopbackTarget`].
    pub fn start_target(target: LoopbackTarget, sink: impl AudioSink) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let (ready_tx, ready_rx) = sync_channel::<std::result::Result<(), String>>(1);
        let (s, c) = (stop.clone(), counters.clone());
        let thread = std::thread::Builder::new()
            .name("veylith-audio-capture".into())
            .spawn(move || capture_thread(target, sink, &s, &c, ready_tx))
            .expect("spawn audio capture thread");
        let mut cap = Self { stop, thread: Some(thread), counters };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(cap),
            // The thread returns the real error after reporting failure.
            Ok(Err(_)) | Err(_) => match cap.join() {
                Err(e) => Err(e),
                Ok(()) => Err(AudioError::ThreadPanicked),
            },
        }
    }

    pub fn stats(&self) -> CaptureStats {
        let c = &self.counters;
        CaptureStats {
            buffers: c.buffers.load(Ordering::Relaxed),
            frames: c.frames.load(Ordering::Relaxed),
            silent_buffers: c.silent_buffers.load(Ordering::Relaxed),
            discontinuities: c.discontinuities.load(Ordering::Relaxed),
            timestamp_errors: c.timestamp_errors.load(Ordering::Relaxed),
            max_buffer_frames: c.max_buffer_frames.load(Ordering::Relaxed),
        }
    }

    /// False once the capture thread has ended (error or stop).
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stops capture and returns the thread's error, if it failed.
    pub fn stop(mut self) -> Result<()> {
        self.join()
    }

    fn join(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        match self.thread.take() {
            Some(t) => t.join().map_err(|_| AudioError::ThreadPanicked)?,
            None => Ok(()),
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        if let Err(e) = self.join() {
            warn!("audio capture ended with error: {e}");
        }
    }
}

/// Starts capture of `pid`'s process tree and feeds it through a
/// [`Packetizer`]: `on_packet` receives exact 5 ms packets on the capture
/// thread, including synthesised silence while the game plays nothing.
pub fn start_packetized(pid: u32, on_packet: impl FnMut(&Packet<'_>) + Send + 'static) -> Result<AudioCapture> {
    start_packetized_target(LoopbackTarget::ProcessTree(pid), on_packet)
}

/// [`start_packetized`] for any [`LoopbackTarget`].
pub fn start_packetized_target(
    target: LoopbackTarget,
    on_packet: impl FnMut(&Packet<'_>) + Send + 'static,
) -> Result<AudioCapture> {
    struct PacketSink<F> {
        p: Packetizer,
        f: F,
    }
    impl<F: FnMut(&Packet<'_>) + Send + 'static> AudioSink for PacketSink<F> {
        fn data(&mut self, samples: &[i16], timestamp_us: u64) {
            self.p.push(samples, timestamp_us, &mut self.f);
        }
        fn idle(&mut self, now_us: u64) {
            self.p.tick(now_us, &mut self.f);
        }
    }
    AudioCapture::start_target(target, PacketSink { p: Packetizer::default(), f: on_packet })
}

// ---------------------------------------------------------------------------

/// Completion handler for ActivateAudioInterfaceAsync: only signals
/// completion; the result is fetched on the capture thread from the
/// operation object returned by the call. `#[implement]` objects are agile by
/// default in windows-rs 0.101 (QueryInterface(IAgileObject) succeeds; see
/// windows-implement `agile: true` default), as the API requires; this is
/// checked at runtime below.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let (m, cv) = &*self.done;
        *m.lock().unwrap() = true;
        cv.notify_all();
        Ok(())
    }
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Activation arguments; boxed so they can be leaked if activation times
/// out while the system may still read them.
struct ActivationArgs {
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
    /// `ManuallyDrop`: windows-rs implements `Drop for PROPVARIANT` with
    /// `PropVariantClear` (windows-0.101 src/extensions/Win32/System/
    /// StructuredStorage.rs), which would `CoTaskMemFree` the BLOB pointer
    /// (our `params`) — observed as heap corruption (0xC0000374).
    pv: ManuallyDrop<PROPVARIANT>,
}

fn activate(target: LoopbackTarget) -> Result<IAudioClient> {
    let (pid, mode) = match target {
        LoopbackTarget::ProcessTree(pid) => (pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE),
        LoopbackTarget::AllExcept(pid) => (pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE),
    };
    let mut args = Box::new(ActivationArgs {
        params: AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: mode,
                },
            },
        },
        pv: ManuallyDrop::new(PROPVARIANT::default()),
    });
    let blob = BLOB {
        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        pBlobData: (&raw mut args.params).cast(),
    };
    // SAFETY: plain-data union writes into a zeroed PROPVARIANT.
    unsafe {
        let inner = &mut *args.pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = blob;
    }

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler { done: done.clone() }.into();
    if handler.cast::<IAgileObject>().is_err() {
        warn!("activation completion handler is not agile; activation may fail");
    }
    let pv: *const PROPVARIANT = &*args.pv;
    let op = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(pv), &handler)?
    };
    let (m, cv) = &*done;
    let completed = *cv
        .wait_timeout_while(m.lock().unwrap(), Duration::from_millis(ACTIVATION_TIMEOUT_MS as u64), |d| !*d)
        .unwrap()
        .0;
    if !completed {
        Box::leak(args);
        return Err(AudioError::ActivationTimeout(ACTIVATION_TIMEOUT_MS));
    }
    let mut hr = HRESULT(0);
    let mut unk = None;
    unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
    hr.ok()?;
    Ok(unk.ok_or_else(|| windows::core::Error::from(E_NOINTERFACE))?.cast::<IAudioClient>()?)
}

fn capture_thread(
    target: LoopbackTarget,
    mut sink: impl AudioSink,
    stop: &AtomicBool,
    counters: &Counters,
    ready: std::sync::mpsc::SyncSender<std::result::Result<(), String>>,
) -> Result<()> {
    let setup = || -> Result<(ComGuard, IAudioClient, IAudioCaptureClient, Event)> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let com = ComGuard;
        let client = activate(target)?;
        match unsafe { client.GetMixFormat() } {
            Ok(p) => debug!("process-loopback GetMixFormat unexpectedly succeeded ({p:?})"),
            Err(e) => debug!("process-loopback GetMixFormat: {e} (expected; explicit format used)"),
        }
        let block_align = (CHANNELS * 2) as u16;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_DURATION_HNS, 0, &fmt, None)? };
        let capture: IAudioCaptureClient = unsafe { client.GetService()? };
        let event = Event(unsafe { CreateEventW(None, false, false, None)? });
        unsafe {
            client.SetEventHandle(event.0)?;
            client.Start()?;
        }
        let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(0);
        info!(?target, buffer_frames, "process-loopback audio capture started (48 kHz s16 stereo)");
        Ok((com, client, capture, event))
    };
    // Drop order: event, capture, client, then COM.
    let (_com, client, capture, event) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return Err(e);
        }
    };
    let _ = ready.send(Ok(()));

    let mut task_index = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }.ok();

    let mut samples: Vec<i16> = Vec::new();
    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            let w = unsafe { WaitForSingleObject(event.0, IDLE_WAKE_MS) };
            if w == WAIT_OBJECT_0 {
                loop {
                    if unsafe { capture.GetNextPacketSize()? } == 0 {
                        break;
                    }
                    let (mut data, mut frames, mut flags, mut qpc_pos) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                    unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc_pos))? };
                    let n = frames as usize * CHANNELS;
                    samples.clear();
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    if silent || data.is_null() {
                        samples.resize(n, 0);
                    } else {
                        // SAFETY: GetBuffer returned `frames` frames of the
                        // format we requested (s16 stereo, 4-byte aligned).
                        samples.extend_from_slice(unsafe { std::slice::from_raw_parts(data as *const i16, n) });
                    }
                    unsafe { capture.ReleaseBuffer(frames)? };

                    let ts_err = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
                    // qpc_pos is the QPC value converted to 100 ns units.
                    let ts = if !ts_err && qpc_pos != 0 { qpc_pos / 10 } else { host_time_us() };
                    counters.buffers.fetch_add(1, Ordering::Relaxed);
                    counters.frames.fetch_add(frames as u64, Ordering::Relaxed);
                    counters.silent_buffers.fetch_add(silent as u64, Ordering::Relaxed);
                    counters.timestamp_errors.fetch_add(ts_err as u64, Ordering::Relaxed);
                    counters.max_buffer_frames.fetch_max(frames as u64, Ordering::Relaxed);
                    if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                        counters.discontinuities.fetch_add(1, Ordering::Relaxed);
                    }
                    sink.data(&samples, ts);
                }
            } else if w != WAIT_TIMEOUT {
                return Err(windows::core::Error::from_thread().into());
            }
            sink.idle(host_time_us());
        }
        Ok(())
    })();

    unsafe {
        let _ = client.Stop();
        if let Some(h) = mmcss {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
    if let Err(e) = &result {
        warn!(?target, "audio capture stopped: {e}");
    }
    result
}
