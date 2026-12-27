//! Audio playback: the host's 48 kHz stereo s16 PCM (PROTOCOL.md AUDIO) into the default output
//! device with WASAPI shared mode, event driven (IAudioClient::Initialize with
//! AUDCLNT_STREAMFLAGS_EVENTCALLBACK + AUTOCONVERTPCM, IAudioRenderClient GetBuffer/ReleaseBuffer;
//! learn.microsoft.com "Rendering a Stream" and "IAudioClient::Initialize").
//!
//! A small jitter buffer (`Ring`) sits between the network and the device: playback starts once
//! [`START_MS`] is queued, and anything above [`MAX_MS`] is dropped so delay cannot build up.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use anyhow::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::Shared;

const RATE: usize = 48_000;
const CH: usize = 2;
/// Queued audio before playback starts (absorbs network jitter).
const START_MS: usize = 30;
/// Above this the oldest audio is dropped (latency cap).
const MAX_MS: usize = 90;

#[derive(Default)]
pub struct Ring {
    q: Mutex<VecDeque<i16>>,
}

impl Ring {
    pub fn push(&self, payload: &[u8]) {
        let mut q = self.q.lock().unwrap();
        q.extend(veylith_protocol::pcm_s16le_samples(payload));
        let max = RATE * CH * MAX_MS / 1000;
        if q.len() > max {
            let target = RATE * CH * START_MS / 1000;
            let drop = (q.len() - target) & !1;
            q.drain(..drop);
        }
    }

    fn take(&self, out: &mut [i16]) -> usize {
        let mut q = self.q.lock().unwrap();
        let n = out.len().min(q.len()) & !1;
        for (o, s) in out.iter_mut().zip(q.drain(..n)) {
            *o = s;
        }
        n
    }

    fn len(&self) -> usize {
        self.q.lock().unwrap().len()
    }

    /// Audio waiting in this ring (not counting the device's own buffer), µs.
    pub fn buffered_us(&self) -> u32 {
        (self.len() / CH * 1_000_000 / RATE) as u32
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

pub fn play(shared: &Shared) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CH as u16,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: (RATE * CH * 2) as u32,
            nBlockAlign: (CH * 2) as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 20 ms device buffer (100 ns units).
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &fmt, None)?;
        let render: IAudioRenderClient = client.GetService()?;
        let event = Event(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(event.0)?;
        let frames_total = client.GetBufferSize()? as usize;
        let mut tmp = vec![0i16; frames_total * CH];
        let mut started = false;
        client.Start()?;
        tracing::info!(buffer_frames = frames_total, "audio playback started (WASAPI shared)");
        while shared.running.load(Ordering::Acquire) {
            if WaitForSingleObject(event.0, 100) != WAIT_OBJECT_0 {
                continue;
            }
            if !started {
                if shared.audio.len() < RATE * CH * START_MS / 1000 {
                    continue;
                }
                started = true;
            }
            let padding = client.GetCurrentPadding()? as usize;
            let free = frames_total.saturating_sub(padding);
            if free == 0 {
                continue;
            }
            let got = shared.audio.take(&mut tmp[..free * CH]) / CH;
            if got == 0 {
                // Underrun: the device plays silence by itself; wait for the cushion again.
                if padding == 0 {
                    started = false;
                }
                continue;
            }
            let buf = render.GetBuffer(got as u32)?;
            std::ptr::copy_nonoverlapping(tmp.as_ptr() as *const u8, buf, got * CH * 2);
            render.ReleaseBuffer(got as u32, 0)?;
        }
        let _ = client.Stop();
    }
    Ok(())
}
