package com.remoteview.client

import android.Manifest
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import androidx.core.content.ContextCompat
import com.remoteview.client.usb.AccessoryLink
import com.remoteview.client.ui.LogScreen
import com.remoteview.client.ui.UsbHostInfo
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.remoteview.client.bench.BenchScreen
import com.remoteview.client.bench.ChipScreen
import com.remoteview.client.net.LanLocks
import com.remoteview.client.net.NetworkWatcher
import com.remoteview.client.net.UsbTetherDetector
import com.remoteview.client.session.SessionController
import com.remoteview.client.usb.AdbReverseLink
import com.remoteview.client.usb.DatagramLink
import com.remoteview.client.usb.LinkSelector
import com.remoteview.client.usb.Route
import com.remoteview.client.ui.DiagnosticsScreen
import com.remoteview.client.ui.HomeScreen
import com.remoteview.client.ui.LanHost
import com.remoteview.client.ui.PinPrompt
import com.remoteview.client.ui.RemoteViewTheme
import com.remoteview.client.ui.SessionScreen
import com.remoteview.client.ui.SettingsScreen
import com.remoteview.client.ui.AppShell
import com.remoteview.client.ui.UpdateDialog
import com.remoteview.client.ui.rememberWidthClass
import com.remoteview.client.update.UpdateController
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel

private const val LAN_OPEN_OTP = "000000"

internal enum class Screen { HOME, SETTINGS, SESSION, DIAG, BENCH, CHIP, LOG }

class MainActivity : ComponentActivity() {

    private lateinit var locks: LanLocks
    private lateinit var watcher: NetworkWatcher
    private lateinit var repo: SettingsRepository
    private lateinit var recentRepo: RecentHostsRepository
    private lateinit var update: UpdateController
    private val uiScope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val recents = mutableStateListOf<LanHost>()
    private var session: SessionController? = null
    private val lanHosts = mutableStateListOf<LanHost>()
    private var screen by mutableStateOf(Screen.HOME)
    private var settings by mutableStateOf(StreamSettings())
    private var usbStarting by mutableStateOf(false)
    private var usbHost by mutableStateOf<UsbHostInfo?>(null)
    private var usbError by mutableStateOf<String?>(null)
    /** Khóa accessory mà người dùng đã chủ động bấm Back thoát: không tự kéo lại cho tới khi cắm lại hoặc bấm Kết nối. */
    private var autoTriedKey: String? = null
    private var usbRetryRunnable: Runnable? = null
    private var usbRetryAttempt = 0
    /** Phiên USB đang ở trạng thái "nối lại" (giữ màn hình phiên, chờ thiết bị cắm lại) + luồng thăm dò. */
    private var relinkSession: SessionController? = null
    private var relinkThread: Thread? = null
    private var relinkStop: java.util.concurrent.atomic.AtomicBoolean? = null

    private val detachReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            RvLog.w("USB accessory bị rút (broadcast)")
            runOnUiThread {
                resetUsbAutoRetry()
                usbHost = null
                autoTriedKey = null
            }
        }
    }
    private var detachRegistered = false
    private var pinPrompt by mutableStateOf<PinPrompt?>(null)
    /** Giữ CPU thức khi phiên đang chạy dù Activity ở nền (cần quyền WAKE_LOCK). */
    private var sessionWake: PowerManager.WakeLock? = null

    private val permissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { result ->
            // Ghi lại kết quả (trước đây bị bỏ qua): thiếu quyền mạng nội bộ làm Wi-Fi/LAN im lặng không chạy.
            RvLog.i("kết quả xin quyền mạng: $result")
            com.remoteview.client.net.LanNet.logPermissions(this, "sau khi xin")
            val hint = com.remoteview.client.net.LanNet.permissionHint(this)
            if (hint != null && screen == Screen.HOME) usbError = hint
        }

    @Volatile private var activityResumed = false

    private val micPermissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { result ->
            val audioGranted = result[Manifest.permission.RECORD_AUDIO] == true ||
                ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
                    PackageManager.PERMISSION_GRANTED
            RvLog.i("kết quả xin quyền micro/thông báo: $result (audioGranted=$audioGranted)")
            session?.onMicPermissionResult(audioGranted)
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        locks = LanLocks(this)
        watcher = NetworkWatcher(this)
        repo = SettingsRepository(this)
        settings = repo.load()
        recentRepo = RecentHostsRepository(this)
        recents.addAll(recentRepo.load().map { LanHost(it.first, it.second) })
        update = UpdateController(this, uiScope)
        if (settings.autoCheckUpdate) update.autoCheck()

        // Không bật hộp thoại xin quyền mạng đè lên màn hình khi app vừa được đánh thức bởi cắm cáp USB.
        val launchedByUsb = intent?.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED
        com.remoteview.client.net.LanNet.logPermissions(this, "onCreate")
        if (!launchedByUsb) {
            requestNetworkPermissions()
        }

        if (!detachRegistered) {
            ContextCompat.registerReceiver(
                this,
                detachReceiver,
                IntentFilter(UsbManager.ACTION_USB_ACCESSORY_DETACHED),
                ContextCompat.RECEIVER_EXPORTED,
            )
            detachRegistered = true
        }

        NativeBridge.callbacks = object : NativeBridge.Callbacks {
            override fun onVideoFrame(data: java.nio.ByteBuffer, ptsUs: Long, flags: Int) {
                session?.submitFrame(data, ptsUs, flags)
            }
            override fun onConnectionState(state: Int, message: String?) {
                // SessionController tự chuyển sang main thread (callback này chạy trên thread Rust không có Looper).
                session?.onNativeState(state, message)
            }
            override fun onHostDiscovered(name: String, address: String) {
                runOnUiThread {
                    val idx = lanHosts.indexOfFirst { it.address == address }
                    if (idx < 0) {
                        // Cùng tên máy nhưng đổi IP (đổi Wi-Fi / DHCP): thay địa chỉ cũ thay vì liệt kê trùng.
                        val byName = lanHosts.indexOfFirst { it.name == name }
                        if (byName >= 0) lanHosts[byName] = LanHost(name, address) else lanHosts.add(LanHost(name, address))
                    } else if (lanHosts[idx].name != name) lanHosts[idx] = LanHost(name, address)
                }
            }
            override fun onStats(rttMs: Float, bitrateKbps: Int, lossPercent: Float) {
                session?.onNativeStats(rttMs, bitrateKbps, lossPercent)
            }
            override fun onAudioPacket(data: ByteArray, ptsUs: Long, codec: Int) {
                session?.onAudio(data, codec)
            }
            override fun onCursorShape(w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) {
                session?.onCursorShape(w, h, hotX, hotY, rgba)
            }
            override fun onCursorPos(x: Int, y: Int, visible: Boolean) {
                session?.onCursorPos(x, y, visible)
            }
            override fun onMicConfig(
                enabled: Boolean,
                bitrateKbps: Int,
                lowDelay: Boolean,
                fec: Boolean,
                dtx: Boolean,
                aecMode: Int,
            ) {
                session?.onMicConfig(enabled, bitrateKbps, lowDelay, fec, dtx, aecMode)
            }
            override fun onMicTelemetry(lossPermille: Int, jitterMs: Int) {
                session?.onMicTelemetry(lossPermille, jitterMs)
            }
        }
        RvLog.i("MainActivity.onCreate, API ${Build.VERSION.SDK_INT}, native=${NativeBridge.available}, intent=${intent?.action}")

        setContent {
            RemoteViewTheme { App() }
        }
        // "Cắm là hiện": mở app bằng intent USB_ACCESSORY_ATTACHED -> tự vào phiên màn hình phụ.
        // Nếu mở từ launcher khi accessory đã cắm sẵn thì onResume -> refreshAccessory cũng bắt được.
        handleUsbIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        RvLog.i("onNewIntent action=${intent.action}")
        handleUsbIntent(intent)
    }

    @Suppress("DEPRECATION")
    private fun accessoryFromIntent(intent: Intent?): UsbAccessory? {
        if (intent == null) return null
        val acc = if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
        } else {
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
        }
        return acc?.takeIf {
            it.manufacturer == AccessoryLink.MANUFACTURER && it.model == AccessoryLink.MODEL
        }
    }

    private fun accessoryKey(acc: UsbAccessory): String = "${acc.description}|${acc.serial}"

    private fun handleUsbIntent(intent: Intent?) {
        if (intent?.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED) {
            val fromIntent = accessoryFromIntent(intent)
            RvLog.i("nhận USB_ACCESSORY_ATTACHED (extra=${fromIntent != null})")
            resetUsbAutoRetry()
            autoTriedKey = null
            val cur = session
            if (cur != null && cur === relinkSession) {
                // Đang nối lại: đánh thức luồng thăm dò để mở accessory mới ngay (không khởi động lại activity).
                RvLog.i("USB_ACCESSORY_ATTACHED khi đang nối lại -> thử mở ngay")
                relinkThread?.interrupt()
                return
            }
            if (cur != null && !cur.isConnected) {
                RvLog.w("USB_ACCESSORY_ATTACHED khi phiên cũ chưa kết nối -> đóng phiên cũ và kết nối lại ngay")
                endSession()
            }
            refreshAccessory(fromIntent)
        }
    }

    /** Đọc accessoryList (hoặc accessory từ intent): cập nhật thẻ USB và tự kết nối nếu chưa bị người dùng Back ra. */
    private fun refreshAccessory(fromIntent: UsbAccessory? = null) {
        val acc = fromIntent ?: AccessoryLink.findAccessory(this)
        if (acc == null) {
            if (usbHost != null) RvLog.i("accessory không còn trong danh sách")
            resetUsbAutoRetry()
            usbHost = null
            autoTriedKey = null
            return
        }
        usbHost = UsbHostInfo(acc.description ?: "", acc.serial)
        val key = accessoryKey(acc)
        RvLog.i("accessory đang cắm: desc='${acc.description}' serial=${if (AccessoryLink.otpOf(acc) != null) "hợp lệ" else "KHÔNG hợp lệ"} auto=${settings.autoConnectUsb}")
        if (settings.autoConnectUsb && session == null && !usbStarting && (fromIntent != null || usbRetryRunnable == null) && autoTriedKey != key) {
            startUsbDisplay(acc)
        }
    }

    private fun cancelUsbAutoRetry() {
        usbRetryRunnable?.let { mainHandler.removeCallbacks(it) }
        usbRetryRunnable = null
    }

    private fun resetUsbAutoRetry() {
        cancelUsbAutoRetry()
        usbRetryAttempt = 0
    }

    /** Tự kết nối lại USB AOA với backoff giới hạn (500 -> 1000 -> 1500 -> 2000ms) khi cáp vẫn cắm. */
    private fun scheduleUsbAutoRetry(reason: String?) {
        if (isDestroyed || isFinishing || !settings.autoConnectUsb) return
        val acc = AccessoryLink.findAccessory(this)
        if (acc == null) {
            usbHost = null
            resetUsbAutoRetry()
            return
        }
        if (autoTriedKey == accessoryKey(acc)) return
        if (usbRetryAttempt >= MAX_USB_AUTO_RETRIES) {
            RvLog.w("USB tự kết nối lại đạt giới hạn ($MAX_USB_AUTO_RETRIES lần), dừng thử lại")
            return
        }
        cancelUsbAutoRetry()
        val delayMs = USB_RETRY_DELAYS_MS[usbRetryAttempt.coerceAtMost(USB_RETRY_DELAYS_MS.lastIndex)]
        usbRetryAttempt++
        RvLog.i("USB tự kết nối lại lần #$usbRetryAttempt sau ${delayMs}ms (lý do: ${reason ?: "-"})")
        val task = Runnable {
            usbRetryRunnable = null
            if (isDestroyed || isFinishing || session != null || usbStarting) return@Runnable
            val curAcc = AccessoryLink.findAccessory(this)
            if (curAcc == null) {
                usbHost = null
                resetUsbAutoRetry()
                return@Runnable
            }
            if (autoTriedKey == accessoryKey(curAcc)) return@Runnable
            startUsbDisplay(curAcc)
        }
        usbRetryRunnable = task
        mainHandler.postDelayed(task, delayMs)
    }

    override fun onResume() {
        super.onResume()
        activityResumed = true
        update.onResume()
        refreshAccessory()
        session?.onActivityResumed()
    }

    override fun onPause() {
        activityResumed = false
        super.onPause()
    }

    /**
     * Ưu tiên: USB accessory -> ADB reverse -> USB tether/LAN -> server.
     * Thăm dò ở thread nền; hai nhánh đầu chạy phiên "Màn hình phụ (USB)".
     */
    private fun startUsbDisplay(preferredAccessory: UsbAccessory? = null, explicitOtp: String? = null) {
        if (usbStarting || session != null) {
            RvLog.i("startUsbDisplay bỏ qua: starting=$usbStarting session=${session != null}")
            return
        }
        cancelUsbAutoRetry()
        usbError = null
        val acc = preferredAccessory ?: AccessoryLink.findAccessory(this)
        val accOtp = AccessoryLink.otpOf(acc)
        RvLog.i("startUsbDisplay: accessory=${acc != null} otpTựĐộng=${accOtp != null}")
        // ADB reverse mặc định dùng PIN mở ("000000") khớp host PIN-less; chỉ hỏi PIN khi host chạy --otp và từ chối.
        val adbOtp = explicitOtp ?: LAN_OPEN_OTP
        usbStarting = true
        Thread({
            val route = LinkSelector.select(applicationContext, UsbTetherDetector(), acc)
            RvLog.i("LinkSelector -> ${route::class.java.simpleName}")
            runOnUiThread {
                usbStarting = false
                if (session != null || isDestroyed) {
                    if (route is Route.Usb) route.link.close()
                    return@runOnUiThread
                }
                when (route) {
                    is Route.Usb -> {
                        var currentLink: DatagramLink? = route.link
                        var currentAoaLink: AccessoryLink? = route.link as? AccessoryLink
                        var aoaZeroByteFails = 0
                        var usbQuickFailCount = 0
                        var aoaBroken = false
                        val otp = if (currentAoaLink != null) {
                            accOtp ?: AccessoryLink.otpOf(AccessoryLink.findAccessory(this))
                        } else adbOtp
                        val s = SessionController(this, settings, usbDisplay = true, otp = otp).also {
                            it.isActivityResumed = { activityResumed }
                            it.onRequestMicPermission = { requestMicPermissions() }
                        }
                        s.onEstablished = {
                            if (session === s) {
                                aoaZeroByteFails = 0
                                usbQuickFailCount = 0
                                aoaBroken = false
                                resetUsbAutoRetry()
                                usbError = null
                            }
                        }
                        s.onAoaSilentFallback = { adbLink ->
                            if (session === s && !isDestroyed && !isFinishing) {
                                aoaBroken = true
                                currentAoaLink = null
                                currentLink = adbLink
                                usbQuickFailCount = 0
                                s.onLinkLost("AOA không phản hồi, chuyển sang ADB reverse")
                                s.attachLink(adbLink, otpOverride = adbOtp)
                            } else {
                                adbLink.close()
                            }
                        }
                        val isPermAuthError = { msg: String? ->
                            msg != null && (
                                msg.contains("OTP", ignoreCase = true) ||
                                msg.contains("auth", ignoreCase = true) ||
                                msg.contains("xác thực", ignoreCase = true) ||
                                msg.contains("từ chối", ignoreCase = true)
                            )
                        }
                        s.onLinkClosed = { reason ->
                            runOnUiThread {
                                if (session === s) {
                                    // Lỗi USB KHÔNG phải "dừng": giữ màn hình phiên + khung cuối, nối lại vô hạn
                                    // cho tới khi người dùng bấm thoát (Back). Chỉ bị từ chối quyền hoặc lỗi auth/OTP vĩnh viễn mới thoát.
                                    if (currentAoaLink?.permissionDenied != true && !isPermAuthError(reason)) {
                                        val wasAoa = currentAoaLink != null
                                        val zeroBytes = (currentLink?.bytesIn ?: 0L) == 0L
                                        val aoaZeroByte = wasAoa && zeroBytes
                                        val isEnodev = reason?.contains("ENODEV", ignoreCase = true) == true
                                        if (zeroBytes) usbQuickFailCount++ else usbQuickFailCount = 0
                                        if (aoaZeroByte) {
                                            aoaZeroByteFails++
                                            if (isEnodev || aoaZeroByteFails >= 2) {
                                                if (!aoaBroken) {
                                                    RvLog.w("usb: AOA đóng ngay ở 0 byte (${reason ?: "-"}) -> ưu tiên chuyển sang ADB reverse")
                                                }
                                                aoaBroken = true
                                            }
                                        }
                                        beginUsbRelink(s, wasAoa, aoaBroken, adbOtp, reason, usbQuickFailCount) { newLink ->
                                            currentLink = newLink
                                            currentAoaLink = newLink as? AccessoryLink
                                        }
                                        return@runOnUiThread
                                    }
                                    endSession()
                                    val detached = currentAoaLink?.detachedByCable == true
                                    val denied = currentAoaLink?.permissionDenied == true
                                    val stillAttached = !detached && currentAoaLink != null && AccessoryLink.isAttached(this)
                                    screen = Screen.HOME
                                    if (stillAttached && !denied && !isPermAuthError(reason) && settings.autoConnectUsb) {
                                        usbError = reason
                                        scheduleUsbAutoRetry(reason)
                                    } else {
                                        usbError = if (detached) null else reason
                                        if (detached) {
                                            usbHost = null
                                            autoTriedKey = null
                                            resetUsbAutoRetry()
                                        }
                                    }
                                }
                            }
                        }
                        s.onNativeFailed = { msg ->
                            runOnUiThread {
                                if (session === s) {
                                    val detached = currentAoaLink?.detachedByCable == true
                                    val stillAttached = !detached && currentAoaLink != null && AccessoryLink.isAttached(this)
                                    if (otp != null && currentAoaLink != null && currentAoaLink?.permissionDenied != true && !isPermAuthError(msg)) {
                                        if ((currentLink?.bytesIn ?: 0L) == 0L) usbQuickFailCount++ else usbQuickFailCount = 0
                                        beginUsbRelink(s, true, aoaBroken, adbOtp, msg, usbQuickFailCount) { newLink ->
                                            currentLink = newLink
                                            currentAoaLink = newLink as? AccessoryLink
                                        }
                                    } else if (stillAttached && !isPermAuthError(msg) && currentAoaLink?.permissionDenied != true && settings.autoConnectUsb) {
                                        endSession()
                                        screen = Screen.HOME
                                        usbError = msg ?: "ghép đôi thất bại"
                                        scheduleUsbAutoRetry(msg)
                                    } else {
                                        sendLogThenEnd(s) {
                                            if (session === s) {
                                                endSession()
                                                screen = Screen.HOME
                                                if (otp != null) usbError = msg ?: "ghép đôi thất bại"
                                                else pinPrompt = PinPrompt(msg ?: "")
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        session = s
                        acquireSessionWake()
                        s.attachLink(route.link)
                        screen = Screen.SESSION
                    }
                    // Tether/LAN/server: dùng đường kết nối LAN (UDP trực tiếp); phiên vẫn ở chế độ màn hình phụ.
                    is Route.Tether -> connectTo(
                        route.localAddress,
                        usbDisplay = true,
                        otp = settings.usbOtp.takeIf { StreamSettings.isValidOtp(it) },
                    )
                    Route.Server -> { usbError = "không tìm thấy đường kết nối USB" }
                }
            }
        }, "rv-link-select").also { it.isDaemon = true; it.start() }
    }

    private fun connectTo(target: String, usbDisplay: Boolean = false, otp: String? = null) {
        if (session != null) {
            RvLog.i("connectTo($target) bỏ qua: đã có phiên đang chạy")
            return
        }
        val pin = otp
            ?: if (!usbDisplay) LAN_OPEN_OTP else settings.usbOtp.takeIf { StreamSettings.isValidOtp(it) }
        if (pin == null) {
            pinPrompt = PinPrompt(error = null, target = target, usbDisplay = usbDisplay)
            return
        }
        val s = SessionController(this, settings, usbDisplay = usbDisplay, otp = pin).also {
            it.isActivityResumed = { activityResumed }
            it.onRequestMicPermission = { requestMicPermissions() }
        }
        s.onNativeFailed = { msg ->
            runOnUiThread {
                if (session === s) {
                    sendLogThenEnd(s) {
                        if (session === s) {
                            endSession()
                            screen = Screen.HOME
                            if (usbDisplay) {
                                pinPrompt = PinPrompt(
                                    error = msg ?: "kết nối thất bại",
                                    target = target,
                                    usbDisplay = true,
                                )
                            } else {
                                usbError = msg ?: "kết nối Wi-Fi/LAN thất bại"
                                RvLog.w("kết nối LAN $target thất bại: $usbError")
                            }
                        }
                    }
                }
            }
        }
        session = s
        acquireSessionWake()
        s.connectLan(target)
        if (session === s) {
            screen = Screen.SESSION
        }
    }

    private fun rememberRecent(target: String) {
        val name = lanHosts.firstOrNull { it.address == target }?.name ?: target
        val list = recentRepo.add(name, target)
        recents.clear()
        recents.addAll(list.map { LanHost(it.first, it.second) })
    }

    @Composable
    private fun App() {
        val widthClass = rememberWidthClass()
        UpdateDialog(update)
        when (screen) {
            Screen.HOME -> AppShell(
                selected = 0,
                onSelect = { if (it == 1) screen = Screen.SETTINGS },
                widthClass = widthClass,
            ) { padding ->
                HomeScreen(
                    lanHosts = lanHosts,
                    recentHosts = recents,
                    onConnect = { target ->
                        rememberRecent(target)
                        connectTo(target, usbDisplay = false, otp = LAN_OPEN_OTP)
                    },
                    widthClass = widthClass,
                    update = update,
                    contentPadding = padding,
                    usbOtp = settings.usbOtp,
                    pinPrompt = pinPrompt,
                    onUsbDisplay = { pinPrompt = PinPrompt(null) },
                    onPinSubmit = { otp ->
                        val prompt = pinPrompt
                        pinPrompt = null
                        settings = settings.copy(usbOtp = otp).also { repo.save(it) }
                        val target = prompt?.target
                        if (prompt != null && target != null) {
                            rememberRecent(target)
                            connectTo(target, usbDisplay = prompt.usbDisplay, otp = otp)
                        } else {
                            autoTriedKey = null
                            resetUsbAutoRetry()
                            startUsbDisplay(explicitOtp = otp)
                        }
                    },
                    onPinDismiss = { pinPrompt = null },
                    usbHost = usbHost,
                    usbBusy = usbStarting,
                    usbError = usbError,
                    onUsbConnect = {
                        autoTriedKey = null
                        resetUsbAutoRetry()
                        startUsbDisplay()
                    },
                    onLog = { screen = Screen.LOG },
                    onDiagnostics = { screen = Screen.DIAG },
                    onBench = { screen = Screen.BENCH },
                )
            }
            Screen.LOG -> {
                BackHandler { screen = Screen.HOME }
                LogScreen(
                    onBack = { screen = Screen.HOME },
                    sessionHandle = { session?.takeIf { it.isConnected }?.nativeHandle ?: 0L },
                )
            }
            Screen.BENCH -> {
                BackHandler { screen = Screen.HOME }
                BenchScreen(onBack = { screen = Screen.HOME }, onChip = { screen = Screen.CHIP })
            }
            Screen.CHIP -> {
                BackHandler { screen = Screen.BENCH }
                ChipScreen(
                    onBack = { screen = Screen.BENCH },
                    sessionHandle = { session?.takeIf { it.isConnected }?.nativeHandle ?: 0L },
                )
            }
            Screen.DIAG -> {
                BackHandler { screen = Screen.HOME }
                DiagnosticsScreen(onBack = { screen = Screen.HOME })
            }
            Screen.SETTINGS -> {
                BackHandler { screen = Screen.HOME }
                AppShell(
                    selected = 1,
                    onSelect = { if (it == 0) screen = Screen.HOME },
                    widthClass = widthClass,
                ) { padding ->
                    SettingsScreen(
                        settings = settings,
                        onChange = { settings = it; repo.save(it) },
                        update = update,
                        widthClass = widthClass,
                        contentPadding = padding,
                    )
                }
            }
            Screen.SESSION -> {
                val s = session
                if (s == null) {
                    screen = Screen.HOME
                } else {
                    BackHandler {
                        resetUsbAutoRetry()
                        if (s.usbDisplay) {
                            val acc = AccessoryLink.findAccessory(this@MainActivity)
                            autoTriedKey = if (acc != null) accessoryKey(acc)
                                else usbHost?.let { "${it.description}|${it.serial}" }
                        }
                        endSession()
                        screen = Screen.HOME
                    }
                    SessionScreen(
                        s,
                        showModifierBar = settings.usbShowModifierBar, // một setting chung cho USB và LAN
                        debugEnabled = settings.debugOverlay,
                        showFpsHud = settings.showFpsHud,
                        onFpsHudChanged = { on -> settings = settings.copy(showFpsHud = on).also { repo.save(it) } },
                    )
                }
            }
        }
    }

    /** Phiên lỗi: gửi log lên máy tính (nếu bật) rồi mới đóng phiên; tối đa chờ 3 giây. */
    private fun sendLogThenEnd(s: SessionController, timeoutMs: Long = 3000L, then: () -> Unit) {
        val h = s.nativeHandle
        if (timeoutMs <= 0L || !settings.autoSendLogOnError || h == 0L || !NativeBridge.available) { then(); return }
        val done = java.util.concurrent.atomic.AtomicBoolean(false)
        val finish = { if (done.compareAndSet(false, true)) then() }
        Thread({
            LogShare.upload(h)
            runOnUiThread { finish() }
        }, "rv-log-autosend").also { it.isDaemon = true; it.start() }
        window.decorView.postDelayed({ finish() }, timeoutMs)
    }

    /** Dừng luồng thăm dò nối lại (người dùng thoát / phiên kết thúc / đã nối được). */
    private fun stopRelink() {
        relinkStop?.set(true)
        relinkThread?.interrupt()
        relinkStop = null
        relinkThread = null
        relinkSession = null
    }

    /**
     * Nối lại USB không giới hạn: giữ [s] (decoder/surface/khung cuối), thăm dò accessoryList mỗi 300 ms
     * (và được đánh thức ngay bởi USB_ACCESSORY_ATTACHED qua onNewIntent), mở lại liên kết rồi bắt tay lại.
     */
    private fun beginUsbRelink(
        s: SessionController,
        wasAoa: Boolean,
        preferAdb: Boolean,
        adbOtp: String,
        reason: String?,
        quickFailCount: Int = 0,
        onNewLink: (DatagramLink) -> Unit = {},
    ) {
        if (session !== s || isDestroyed || isFinishing) return
        val t0 = SystemClock.elapsedRealtime()
        RvLog.w("usb: mất kết nối (đổi vai trò sạc?) → chờ thiết bị… (${reason ?: "-"}, fails=$quickFailCount)")
        stopRelink()
        s.onLinkLost(reason)
        val stop = java.util.concurrent.atomic.AtomicBoolean(false)
        relinkStop = stop
        relinkSession = s
        val appCtx = applicationContext
        val th = Thread({
            var attempts = 0
            while (!stop.get()) {
                val delayMs = LinkSelector.relinkBackoffMs(quickFailCount, attempts, preferAdb)
                try { Thread.sleep(delayMs) } catch (_: InterruptedException) { /* đánh thức bởi ATTACHED */ }
                if (stop.get()) break
                attempts++
                val acc = AccessoryLink.findAccessory(appCtx)
                val allowAdb = preferAdb || !wasAoa || (SystemClock.elapsedRealtime() - t0 >= 1000L)
                val link: DatagramLink? = when {
                    // Khi AOA vừa đóng ngay với ENODEV / 0 byte (accessory treo trong khi host đang ở chế độ USB thường 04e8:6864),
                    // thử ADB reverse TRƯỚC và giữ nguyên socket đã kết nối; chỉ thử lại AOA thưa mỗi ~2 giây (5 vòng).
                    preferAdb && allowAdb -> {
                        AdbReverseLink.tryConnect()
                            ?: if (acc != null && attempts % 5 == 0) AccessoryLink(appCtx, acc) else null
                    }
                    acc != null -> AccessoryLink(appCtx, acc)
                    allowAdb -> AdbReverseLink.tryConnect()
                    else -> null
                }
                if (link == null) continue
                runOnUiThread {
                    if (stop.get() || session !== s || isDestroyed || isFinishing) {
                        link.close()
                        return@runOnUiThread
                    }
                    RvLog.i("usb: nối lại sau ${SystemClock.elapsedRealtime() - t0} ms -> mở liên kết ${link.name}")
                    relinkStop = null
                    relinkThread = null
                    relinkSession = null
                    usbHost = acc?.let { UsbHostInfo(it.description ?: "", it.serial) } ?: usbHost
                    onNewLink(link)
                    val otpOverride = if (link is AdbReverseLink) adbOtp else null
                    s.attachLink(link, otpOverride = otpOverride)
                }
                return@Thread
            }
        }, "rv-usb-relink").also { it.isDaemon = true }
        relinkThread = th
        th.start()
    }

    private fun endSession() {
        RvLog.i("endSession")
        stopRelink()
        val s = session
        session = null
        // SessionController.release() tự gọi nativeDisconnect trên thread nền (không chặn UI thread).
        s?.release()
        releaseSessionWake()
    }

    private fun acquireSessionWake() {
        try {
            var wl = sessionWake
            if (wl == null) {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                wl = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "rv:session")
                wl.setReferenceCounted(false)
                sessionWake = wl
            }
            if (!wl.isHeld) wl.acquire()
        } catch (e: Exception) {
            RvLog.w("không lấy được WAKE_LOCK", e)
        }
    }

    private fun releaseSessionWake() {
        try {
            val wl = sessionWake
            if (wl != null && wl.isHeld) wl.release()
        } catch (e: Exception) {
            RvLog.w("nhả WAKE_LOCK lỗi", e)
        }
    }

    override fun onStart() {
        super.onStart()
        locks.acquire()
        watcher.start()
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        // Đã mở từ cáp USB thì lúc này mới hỏi quyền mạng (chưa hỏi ở onCreate); đồng thời hỏi lại nếu lần trước chưa cấp.
        if (!netPermAsked && com.remoteview.client.net.LanNet.missingPermissions(this).isNotEmpty() && session == null) {
            requestNetworkPermissions()
        }
        if (NativeBridge.available) {
            RvLog.i("LAN: ${com.remoteview.client.net.LanNet.bindForLan(this, null)}")
            NativeBridge.nativeStartDiscovery()
            session?.let { if (it.nativeHandle != 0L) NativeBridge.nativePauseVideo(it.nativeHandle, false) }
        }
        session?.onAppForeground()
    }

    override fun onStop() {
        // Âm thanh dừng khi ra nền (WAKE_LOCK vẫn giữ để phiên không bị ngắt).
        session?.onAppBackground()
        // Gửi PauseVideo để host dừng chụp/mã hóa khi app ra nền.
        if (NativeBridge.available) {
            session?.let { if (it.nativeHandle != 0L) NativeBridge.nativePauseVideo(it.nativeHandle, true) }
            NativeBridge.nativeStopDiscovery()
        }
        watcher.stop()
        locks.release()
        super.onStop()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        session?.onWindowFocusChanged(hasFocus)
    }

    override fun onDestroy() {
        cancelUsbAutoRetry()
        if (detachRegistered) {
            detachRegistered = false
            try { unregisterReceiver(detachReceiver) } catch (_: Exception) {}
        }
        update.release()
        uiScope.cancel()
        endSession()
        com.remoteview.client.net.LanNet.unbind(this)
        NativeBridge.callbacks = null
        super.onDestroy()
    }

    private var netPermAsked = false

    private fun requestNetworkPermissions() {
        netPermAsked = true
        val perms = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.NEARBY_WIFI_DEVICES) != PackageManager.PERMISSION_GRANTED
        ) {
            perms += Manifest.permission.NEARBY_WIFI_DEVICES
        }
        // Android 16+: quyền mạng cục bộ. Tên chuỗi chưa xác minh với SDK 36 thật.
        if (Build.VERSION.SDK_INT >= 36 &&
            ContextCompat.checkSelfPermission(this, "android.permission.ACCESS_LOCAL_NETWORK") != PackageManager.PERMISSION_GRANTED
        ) {
            perms += "android.permission.ACCESS_LOCAL_NETWORK"
        }
        if (perms.isNotEmpty()) {
            RvLog.i("xin quyền mạng: ${perms.joinToString()}")
            try { permissionLauncher.launch(perms.toTypedArray()) } catch (e: Exception) { RvLog.w("không mở được hộp thoại quyền", e) }
        }
    }

    private fun requestMicPermissions() {
        val perms = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            perms += Manifest.permission.RECORD_AUDIO
        }
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            perms += Manifest.permission.POST_NOTIFICATIONS
        }
        if (perms.isEmpty()) {
            session?.onMicPermissionResult(audioGranted = true)
            return
        }
        RvLog.i("xin quyền micro/thông báo: ${perms.joinToString()}")
        try {
            micPermissionLauncher.launch(perms.toTypedArray())
        } catch (e: Exception) {
            RvLog.w("không mở được hộp thoại xin quyền micro", e)
            session?.onMicPermissionResult(audioGranted = false)
        }
    }

    companion object {
        private val USB_RETRY_DELAYS_MS = longArrayOf(500L, 1000L, 1500L, 2000L)
        private const val MAX_USB_AUTO_RETRIES = 60
    }
}
