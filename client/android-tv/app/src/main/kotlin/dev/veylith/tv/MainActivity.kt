package dev.veylith.tv

import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Bundle
import android.text.InputType
import android.util.Log
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import java.net.ConnectException
import java.net.SocketTimeoutException
import javax.net.ssl.SSLException

/**
 * Host screen: hosts found on the LAN (mDNS `_veylith._tcp` via NsdManager) plus manual IP entry, paired
 * state, Connect (TLS 1.3 protocol v1) -> pairing screen (unpinned host) or library. Settings and "forget".
 * The insecure Dev stream v0 is reachable only with the intent extra `--ez insecure_dev_stream true`.
 *
 * Intent extras: `host` (prefill), `autoconnect` (connect at once), `insecure_dev_stream` (show the v0 button),
 * plus the DecoderConfig developer extras (passed through to the stream screen).
 */
class MainActivity : ConsoleActivity() {
    private lateinit var prefs: Prefs
    private lateinit var hostField: EditText
    private lateinit var status: TextView
    private lateinit var discovered: LinearLayout
    private lateinit var connectButton: View
    private var busy = false
    private var nsd: NsdManager? = null
    private var discovery: NsdManager.DiscoveryListener? = null
    private val found = LinkedHashMap<String, Triple<String, Int, String?>>() // name -> (ip, port, fp hint)
    private val resolveQueue = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    /** Paired host -> reachable (null while the check runs). */
    private val pairedState = LinkedHashMap<String, Boolean?>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefs = Prefs(this)
        val initial = intent.getStringExtra("host") ?: prefs.host

        val root = Ui.backdrop(this)
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(48), dp(34), dp(48), dp(24))
        }
        col.addView(Ui.brand(this, 24f))
        col.addView(TextView(this).apply {
            text = "Play your PC games on this TV"; textSize = 20f; setTextColor(Ui.TEXT)
            typeface = android.graphics.Typeface.create("sans-serif-medium", android.graphics.Typeface.NORMAL)
            setPadding(0, dp(18), 0, dp(2))
        })
        col.addView(TextView(this).apply {
            text = "Choose your PC. The first time, you confirm it with a PIN shown on the PC."
            textSize = 13f; setTextColor(Ui.MUTED); setPadding(0, 0, 0, dp(22))
        })
        col.addView(Ui.section(this, "PCs on your network"))
        discovered = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; setPadding(dp(12), dp(12), dp(12), dp(10)); clipChildren = false; clipToPadding = false }
        col.addView(HorizontalScrollView(this).apply { isHorizontalScrollBarEnabled = false; clipChildren = false; clipToPadding = false; addView(discovered) },
            LinearLayout.LayoutParams(-1, -2).apply { leftMargin = -dp(12) })
        renderSearching()

        col.addView(Ui.section(this, "Or connect by IP address").apply { setPadding(0, dp(18), 0, dp(8)) })
        val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        hostField = EditText(this).apply {
            setText(initial); hint = "192.168.x.y"
            textSize = 17f; setTextColor(Ui.TEXT); setHintTextColor(Ui.FAINT)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            imeOptions = EditorInfo.IME_ACTION_GO; isSingleLine = true
            background = Ui.focusBackground(context, Color.argb(200, 21, 24, 30), 10)
            setPadding(dp(14), dp(8), dp(14), dp(8))
            setOnEditorActionListener { _, _, _ -> connect(text.toString()); true }
        }
        row.addView(hostField, LinearLayout.LayoutParams(dp(250), LinearLayout.LayoutParams.WRAP_CONTENT))
        connectButton = Ui.button(this, "Connect", Ui.ACCENT, 15f) { connect(hostField.text.toString()) }.apply { setPadding(dp(22), dp(8), dp(22), dp(8)) }
        row.addView(connectButton, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT).apply { leftMargin = dp(10) })
        col.addView(row)

        status = TextView(this).apply { textSize = 12f; setTextColor(Ui.MUTED); setPadding(0, dp(10), 0, 0) }
        col.addView(status)
        col.addView(View(this), LinearLayout.LayoutParams(1, 0, 1f))

        val footer = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        footer.addView(TextView(this).apply {
            text = "END-TO-END ENCRYPTED   ·   TLS 1.3   ·   PIN PAIRING"; textSize = 10f; setTextColor(Ui.FAINT); letterSpacing = 0.16f
        }, LinearLayout.LayoutParams(0, -2, 1f))
        fun small(label: String, fill: Int = Color.argb(200, 21, 24, 30), action: () -> Unit) =
            Ui.button(this, label, fill, 13f, action).apply { setPadding(dp(14), dp(6), dp(14), dp(6)) }
        if (intent.getBooleanExtra("insecure_dev_stream", false)) {
            footer.addView(small("INSECURE dev stream v0", Ui.DANGER) { startInsecureDevStream() }, marginStart())
        }
        footer.addView(small("Settings") { startActivity(Intent(this, SettingsActivity::class.java)) }, marginStart())
        footer.addView(small("Forget pairing") { forget() }, marginStart())
        col.addView(footer)

        root.addView(col, android.widget.FrameLayout.LayoutParams(-1, -1))
        setContentView(root)
        hostField.nextFocusDownId = connectButton.also { it.id = View.generateViewId() }.id
        connectButton.requestFocus()
        updateStatus(initial)

        if (intent.getBooleanExtra("autoconnect", false) && initial.isNotBlank()) connect(initial)
    }

    override fun onResume() {
        super.onResume()
        updateStatus(hostField.text.toString().trim())
        startDiscovery()
        checkPaired()
    }

    /** Paired PCs are listed even when discovery cannot see them (switched off, or reached over
     *  Tailscale, which does not carry mDNS); a TCP connect to the control port says if one is up. */
    private fun checkPaired() {
        val hosts = prefs.pairedHosts()
        pairedState.keys.retainAll(hosts.toSet())
        for (h in hosts) {
            if (!pairedState.containsKey(h)) pairedState[h] = null
            async({ reachable(h) }) { r -> pairedState[h] = r.getOrDefault(false); renderFound() }
        }
        renderFound()
    }

    private fun reachable(host: String): Boolean {
        val colon = host.lastIndexOf(':')
        val port = if (colon > 0) host.substring(colon + 1).toIntOrNull() else null
        val addr = if (port != null) host.substring(0, colon) else host
        return try {
            java.net.Socket().use { it.connect(java.net.InetSocketAddress(addr, port ?: ControlProtocol.PORT), 2500) }
            true
        } catch (_: Exception) { false }
    }

    override fun onPause() { stopDiscovery(); super.onPause() }

    private fun marginStart() = LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT).apply { leftMargin = dp(10) }

    private fun renderSearching() {
        discovered.removeAllViews()
        discovered.addView(LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL; background = Ui.glass(context, 14)
            setPadding(dp(18), dp(14), dp(22), dp(14))
            addView(android.widget.ProgressBar(context).apply {
                isIndeterminate = true
                indeterminateTintList = android.content.res.ColorStateList.valueOf(Ui.ACCENT)
            }, LinearLayout.LayoutParams(dp(22), dp(22)))
            addView(TextView(context).apply { text = "Looking for PCs running Veylith..."; textSize = 14f; setTextColor(Ui.MUTED); setPadding(dp(12), 0, 0, 0) })
        })
    }

    /** One discovered PC as a big focusable card. */
    private fun hostCard(name: String, host: String, badge: String, badgeColor: Int, onLongClick: (() -> Unit)? = null, onClick: () -> Unit): View {
        val focusBg = android.graphics.drawable.StateListDrawable().apply {
            fun s(stroke: Int, w: Int, fill: Int) = android.graphics.drawable.GradientDrawable().apply {
                setColor(fill); cornerRadius = dp(16).toFloat(); setStroke(dp(w), stroke)
            }
            addState(intArrayOf(android.R.attr.state_focused), s(Ui.ACCENT, 2, Color.argb(225, 30, 34, 43)))
            addState(intArrayOf(), s(Color.argb(60, 255, 255, 255), 1, Color.argb(200, 21, 24, 30)))
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL
            background = focusBg; isFocusable = true; isClickable = true
            setPadding(dp(18), dp(16), dp(22), dp(16)); elevation = dp(4).toFloat()
            setOnClickListener { onClick() }
            if (onLongClick != null) setOnLongClickListener { onLongClick(); true }
            setOnFocusChangeListener { v, has -> v.animate().scaleX(if (has) 1.05f else 1f).scaleY(if (has) 1.05f else 1f).translationZ(if (has) dp(10).toFloat() else 0f).setDuration(150).start() }
            // monitor icon: screen + stand
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER_HORIZONTAL
                addView(View(context).apply {
                    background = android.graphics.drawable.GradientDrawable(android.graphics.drawable.GradientDrawable.Orientation.TL_BR, intArrayOf(Ui.ACCENT, Ui.ACCENT2)).apply { cornerRadius = dp(5).toFloat() }
                }, LinearLayout.LayoutParams(dp(46), dp(30)))
                addView(View(context).apply { setBackgroundColor(Ui.MUTED) }, LinearLayout.LayoutParams(dp(4), dp(6)))
                addView(View(context).apply {
                    background = android.graphics.drawable.GradientDrawable().apply { cornerRadius = dp(2).toFloat(); setColor(Ui.MUTED) }
                }, LinearLayout.LayoutParams(dp(20), dp(3)))
            })
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL; setPadding(dp(16), 0, 0, 0)
                addView(TextView(context).apply {
                    text = name; textSize = 17f; setTextColor(Ui.TEXT); setTypeface(typeface, android.graphics.Typeface.BOLD)
                    maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.END
                })
                addView(TextView(context).apply { text = if (isTailscale(host)) "$host  ·  Tailscale" else host; textSize = 12f; setTextColor(Ui.MUTED) })
                addView(TextView(context).apply {
                    text = badge; textSize = 9.5f; letterSpacing = 0.14f; setTextColor(badgeColor)
                    setTypeface(typeface, android.graphics.Typeface.BOLD); setPadding(dp(7), dp(2), dp(7), dp(2))
                    background = android.graphics.drawable.GradientDrawable().apply {
                        cornerRadius = dp(4).toFloat(); setColor(Color.argb(40, Color.red(badgeColor), Color.green(badgeColor), Color.blue(badgeColor)))
                    }
                }, LinearLayout.LayoutParams(-2, -2).apply { topMargin = dp(6) })
            }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
    }

    private fun label(t: String) = TextView(this).apply {
        text = t; textSize = 22f; setTextColor(Ui.TEXT); setPadding(0, dp(16), 0, dp(8))
    }

    private fun updateStatus(host: String) {
        if (host.isBlank()) { status.text = ""; return }
        val pin = prefs.pinned(host)
        status.text = if (pin != null) "Paired with ${prefs.hostName(host)} (host key ${pin.take(16)}...)"
        else "Not paired with $host yet: you will be asked for the PIN shown on the PC."
        status.setTextColor(if (pin != null) Ui.OK else Ui.MUTED)
    }

    private fun forget() {
        val host = hostField.text.toString().trim()
        if (prefs.pinned(host) == null) { status.text = "$host is not paired."; return }
        prefs.forget(host)
        HostSession.disconnect()
        updateStatus(host)
    }

    private fun connect(raw: String) {
        val host = raw.trim()
        if (host.isEmpty()) { hostField.error = "Enter host IP"; hostField.requestFocus(); return }
        if (busy) return
        busy = true
        prefs.host = host
        status.text = "Connecting to $host ..."; status.setTextColor(Ui.MUTED)
        async({ HostSession.connect(this, host) }) { r ->
            busy = false
            r.onSuccess { res ->
                when (res) {
                    is HostSession.ConnectResult.Ready -> openLibrary()
                    HostSession.ConnectResult.NeedsPairing -> startActivity(passExtras(Intent(this, PairActivity::class.java)))
                    is HostSession.ConnectResult.FingerprintChanged -> fingerprintChanged(host, res)
                }
            }.onFailure { e ->
                Log.w("VEYLITH", "connect failed", e)
                updateStatus(host)
                val mac = prefs.mac(host)
                if (mac == null || isFinishing || isDestroyed) Ui.error(this, "Cannot connect to $host", describe(e))
                else offerWake(host, mac, describe(e))
            }
        }
    }

    private fun offerWake(host: String, mac: String, reason: String) {
        val away = if (isTailscale(host)) "\n\nWake-on-LAN only works from the same home network as the PC, not over Tailscale." else ""
        android.app.AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("${prefs.hostName(host) ?: host} is offline")
            .setMessage(reason + "\n\nIf the PC is asleep or off, Veylith can try to wake it (Wake-on-LAN must be on in the PC's network adapter settings, and in the BIOS for a PC that is shut down)." + away)
            .setPositiveButton("Wake PC") { _, _ -> wake(host, mac) }
            .setNeutralButton("Try to connect") { _, _ -> hostField.setText(host); connect(host) }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun confirmForget(host: String) {
        android.app.AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Forget ${prefs.hostName(host) ?: host}?")
            .setMessage("This device will need the PIN from the PC again to connect to $host.")
            .setPositiveButton("Forget") { _, _ ->
                prefs.forget(host)
                if (HostSession.hostKey == host) HostSession.disconnect()
                pairedState.remove(host); updateStatus(hostField.text.toString().trim()); renderFound()
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    /** Sends the Wake-on-LAN packet, then tries to connect every 5 s for up to a minute. */
    private fun wake(host: String, mac: String) {
        status.text = "Waking the PC..."; status.setTextColor(Ui.MUTED)
        async({ WakeOnLan.send(mac, host) }) { r ->
            if ((r.getOrNull() ?: 0) == 0) { status.text = "Could not send the wake-up packet."; status.setTextColor(Ui.ERROR); return@async }
            val start = System.currentTimeMillis()
            fun retry() {
                if (isFinishing || isDestroyed) return
                val left = 60 - (System.currentTimeMillis() - start) / 1000
                if (left <= 0) { status.text = "The PC did not answer. Check that Wake-on-LAN is on, or start it by hand."; status.setTextColor(Ui.ERROR); return }
                status.text = "Wake-up sent. Waiting for the PC... (${left} s)"
                async({ HostSession.connect(this, host) }) { c ->
                    val res = c.getOrNull()
                    when {
                        res is HostSession.ConnectResult.Ready -> openLibrary()
                        res != null -> connect(host)
                        else -> status.postDelayed({ retry() }, 5000)
                    }
                }
            }
            status.postDelayed({ retry() }, 5000)
        }
    }

    private fun openLibrary() {
        startActivity(passExtras(Intent(this, LibraryActivity::class.java)))
    }

    private fun passExtras(i: Intent): Intent {
        for (k in DecoderConfig.EXTRAS) intent.extras?.get(k)?.let { v -> i.putExtra(k, v.toString()) }
        return i
    }

    private fun fingerprintChanged(host: String, r: HostSession.ConnectResult.FingerprintChanged) {
        AlertDialog.Builder(this).setTitle("HOST KEY CHANGED")
            .setMessage("The host at $host presented a different key than the one paired with this TV.\n\n" +
                "Pinned: ${r.expected.take(32)}...\nNow:    ${r.actual.take(32)}...\n\n" +
                "This happens if the host was reinstalled, or if someone is intercepting the connection. " +
                "Not connecting. Re-pair only if you know the host was reset.")
            .setPositiveButton("Cancel", null)
            .setNegativeButton("Forget and re-pair") { _, _ -> prefs.forget(host); updateStatus(host); connect(host) }
            .show()
    }

    // ------------------------------------------------------------ mDNS discovery

    private fun startDiscovery() {
        if (discovery != null) return
        val m = getSystemService(Context.NSD_SERVICE) as NsdManager
        nsd = m
        val l = object : NsdManager.DiscoveryListener {
            override fun onStartDiscoveryFailed(serviceType: String?, errorCode: Int) { Log.w("VEYLITH", "NSD start failed $errorCode") }
            override fun onStopDiscoveryFailed(serviceType: String?, errorCode: Int) {}
            override fun onDiscoveryStarted(serviceType: String?) { Log.i("VEYLITH", "NSD discovery started") }
            override fun onDiscoveryStopped(serviceType: String?) {}
            override fun onServiceFound(info: NsdServiceInfo) { runOnUiThread { enqueueResolve(info) } }
            override fun onServiceLost(info: NsdServiceInfo) {
                runOnUiThread { if (found.remove(info.serviceName) != null) renderFound() }
            }
        }
        discovery = l
        try { m.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, l) } catch (e: Exception) {
            Log.w("VEYLITH", "NSD unavailable", e); discovery = null
        }
    }

    private fun stopDiscovery() {
        val l = discovery ?: return
        discovery = null
        try { nsd?.stopServiceDiscovery(l) } catch (_: Exception) {}
    }

    private fun enqueueResolve(info: NsdServiceInfo) {
        resolveQueue.addLast(info)
        resolveNext()
    }

    /** NsdManager resolves one service at a time. */
    @Suppress("DEPRECATION")
    private fun resolveNext() {
        if (resolving) return
        val info = resolveQueue.removeFirstOrNull() ?: return
        resolving = true
        nsd?.resolveService(info, object : NsdManager.ResolveListener {
            override fun onResolveFailed(si: NsdServiceInfo?, errorCode: Int) {
                runOnUiThread { resolving = false; resolveNext() }
            }
            override fun onServiceResolved(si: NsdServiceInfo) {
                val ip = si.host?.hostAddress
                val fp = si.attributes["fp"]?.let { String(it, Charsets.UTF_8) }
                Log.i("VEYLITH", "NSD resolved ${si.serviceName} -> $ip:${si.port} fp=$fp")
                runOnUiThread {
                    resolving = false
                    if (ip != null && !ip.contains(':')) { found[si.serviceName] = Triple(ip, si.port, fp); renderFound() }
                    resolveNext()
                }
            }
        }) ?: run { resolving = false }
    }

    private fun renderFound() {
        val foundHosts = found.values.map { (ip, port, _) -> if (port == ControlProtocol.PORT) ip else "$ip:$port" }.toSet()
        // One card per PC (pinned key): a PC discovery found is shown as found; otherwise its best
        // paired address: answering on the home network, then answering over Tailscale, then (none
        // answers) the home-network one, where Wake-on-LAN works.
        val foundKeys = foundHosts.mapNotNull { prefs.pinned(it)?.lowercase() }.toSet()
        fun rank(h: String): Int = when (pairedState[h]) { true -> 0; null -> 2; false -> 4 } + if (isTailscale(h)) 1 else 0
        val extra = pairedState.keys
            .filter { it !in foundHosts && prefs.pinned(it) != null }
            .groupBy { prefs.pinned(it)!!.lowercase() }
            .filterKeys { it !in foundKeys }
            .values.map { hosts -> hosts.minWith(compareBy<String>({ rank(it) }, { it })) }
            .associateWith { pairedState[it] }
        if (found.isEmpty() && extra.isEmpty()) { renderSearching(); return }
        val hadFocus = currentFocus == connectButton || currentFocus == null || discovered.hasFocus()
        discovered.removeAllViews()
        for ((name, v) in found) {
            val (ip, port, fp) = v
            val host = if (port == ControlProtocol.PORT) ip else "$ip:$port"
            val pin = prefs.pinned(host)
            // The TXT fingerprint is only a display hint; trust comes from pairing + pinning.
            val (badge, color) = when {
                pin == null -> "NEW  ·  PAIR WITH PIN" to Ui.ACCENT2
                fp != null && !pin.startsWith(fp.lowercase()) -> "KEY DIFFERS FROM PAIRED" to Ui.ERROR
                else -> "PAIRED" to Ui.OK
            }
            discovered.addView(hostCard(name, host, badge, color, onLongClick = if (pin != null) ({ confirmForget(host) }) else null) { hostField.setText(host); connect(host) },
                LinearLayout.LayoutParams(dp(300), LinearLayout.LayoutParams.WRAP_CONTENT).apply { rightMargin = dp(16) })
        }
        // Paired PCs discovery did not find: off or asleep, or on another network (Tailscale).
        for ((host, up) in extra) {
            val mac = prefs.mac(host)
            val wakeable = up == false && mac != null
            val (badge, color) = when {
                up == null -> "PAIRED  ·  CHECKING..." to Ui.MUTED
                up -> "PAIRED  ·  ONLINE" to Ui.OK
                wakeable -> "OFFLINE  ·  SELECT TO WAKE" to Ui.ERROR
                else -> "OFFLINE" to Ui.ERROR
            }
            discovered.addView(hostCard(prefs.hostName(host) ?: host, host, badge, color, onLongClick = { confirmForget(host) }) {
                hostField.setText(host)
                if (wakeable && mac != null) offerWake(host, mac, "No answer from the PC at $host.") else connect(host)
            }, LinearLayout.LayoutParams(dp(300), LinearLayout.LayoutParams.WRAP_CONTENT).apply { rightMargin = dp(16) })
        }
        if (hadFocus) discovered.getChildAt(0)?.requestFocus()
    }

    // ------------------------------------------------------------ insecure v0 (debug only)

    private fun startInsecureDevStream() {
        val host = hostField.text.toString().trim().substringBefore(':')
        if (host.isEmpty()) { hostField.error = "Enter host IP"; return }
        val i = passExtras(Intent(this, StreamActivity::class.java)).putExtra("host", host).putExtra(StreamActivity.EXTRA_INSECURE_V0, true)
        startActivity(i)
    }

    companion object {
        const val SERVICE_TYPE = "_veylith._tcp."

        /** 100.64.0.0/10, the range Tailscale assigns from. */
        fun isTailscale(host: String): Boolean {
            val o = host.substringBefore(':').split('.').mapNotNull { it.toIntOrNull() }
            return o.size == 4 && o[0] == 100 && o[1] in 64..127
        }

        fun describe(e: Throwable): String = when (e) {
            is SocketTimeoutException -> "No answer from the host (timeout). Is `veylith-host serve` running, and does the PC firewall allow TCP 48100 from the TV?"
            is ConnectException -> "Connection refused: nothing listens on TCP 48100. Start `veylith-host serve` on the PC.\n(${e.message})"
            is SSLException -> "Secure handshake failed: ${e.message}"
            is HostErrorException -> e.message ?: "host error"
            else -> "${e.javaClass.simpleName}: ${e.message}"
        }
    }
}
