package com.remoteview.client.service

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import com.remoteview.client.MainActivity
import com.remoteview.client.R
import com.remoteview.client.RvLog
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Foreground Service cho phiên Virtual Microphone + Media Playback (Android 14–17 While-In-Use).
 *
 * - Chỉ khởi động lần đầu khi [MainActivity] đang hiển thị (`isActivityResumed == true`).
 * - Hiển thị thông báo thường trực với 2 nút thao tác nhanh: **Tắt/Bật tiếng** và **Tắt mic**.
 * - Các nút thông báo định tuyến qua Intent tới service -> chuyển tiếp về [actionListener]
 *   (và phát local broadcast trong package) để [com.remoteview.client.session.SessionController] xử lý.
 */
class RemoteViewSessionService : Service() {

    interface ActionListener {
        fun onToggleMuteFromNotification()
        fun onStopMicFromNotification()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        ensureChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP_SERVICE -> {
                stopSelfCleanly()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_MUTE -> {
                RvLog.i("fgs: người dùng bấm Tắt/Bật tiếng từ thông báo")
                actionListener?.onToggleMuteFromNotification()
                sendBroadcast(Intent(ACTION_TOGGLE_MUTE).setPackage(packageName))
                return START_NOT_STICKY
            }
            ACTION_STOP_MIC -> {
                RvLog.i("fgs: người dùng bấm Tắt mic từ thông báo")
                actionListener?.onStopMicFromNotification()
                sendBroadcast(Intent(ACTION_STOP_MIC).setPackage(packageName))
                stopSelfCleanly()
                return START_NOT_STICKY
            }
        }

        val muted = intent?.getBooleanExtra(EXTRA_MUTED, false) ?: false
        val pausedByOs = intent?.getBooleanExtra(EXTRA_PAUSED_BY_OS, false) ?: false
        val isHeadset = intent?.getBooleanExtra(EXTRA_IS_HEADSET, false) ?: false
        val notification = buildNotification(muted = muted, pausedByOs = pausedByOs, isHeadset = isHeadset)

        val hasMicPerm = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        val fgTypes = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            if (hasMicPerm) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            } else {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            }
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        } else {
            0
        }

        return try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, fgTypes)
            runningFlag.set(true)
            START_NOT_STICKY
        } catch (t: Throwable) {
            RvLog.w("fgs: startForeground thất bại (${t.javaClass.simpleName}: ${t.message})")
            runningFlag.set(false)
            stopSelf()
            START_NOT_STICKY
        }
    }

    override fun onDestroy() {
        runningFlag.set(false)
        super.onDestroy()
    }

    private fun stopSelfCleanly() {
        runningFlag.set(false)
        runCatching { ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE) }
        stopSelf()
    }

    private fun ensureChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (nm.getNotificationChannel(CHANNEL_ID) != null) return
        val channel = NotificationChannel(
            CHANNEL_ID,
            getString(R.string.mic_notif_channel_name),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = getString(R.string.mic_notif_channel_desc)
            setShowBadge(false)
            enableLights(false)
            enableVibration(false)
        }
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(muted: Boolean, pausedByOs: Boolean, isHeadset: Boolean): Notification {
        val openAppIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val contentPi = PendingIntent.getActivity(
            this,
            REQ_OPEN_APP,
            openAppIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val toggleMuteIntent = Intent(this, RemoteViewSessionService::class.java).apply {
            action = ACTION_TOGGLE_MUTE
        }
        val toggleMutePi = PendingIntent.getService(
            this,
            REQ_TOGGLE_MUTE,
            toggleMuteIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val stopMicIntent = Intent(this, RemoteViewSessionService::class.java).apply {
            action = ACTION_STOP_MIC
        }
        val stopMicPi = PendingIntent.getService(
            this,
            REQ_STOP_MIC,
            stopMicIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val title = when {
            pausedByOs -> getString(R.string.mic_notif_title_paused)
            muted -> getString(R.string.mic_notif_title_muted)
            else -> getString(R.string.mic_notif_title_active)
        }
        val body = if (isHeadset) {
            getString(R.string.mic_notif_body_headset)
        } else {
            getString(R.string.mic_notif_body_speaker)
        }
        val muteLabel = if (muted) {
            getString(R.string.mic_notif_action_unmute)
        } else {
            getString(R.string.mic_notif_action_mute)
        }

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setContentTitle(title)
            .setContentText(body)
            .setContentIntent(contentPi)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .addAction(
                if (muted) android.R.drawable.ic_lock_silent_mode_off else android.R.drawable.ic_lock_silent_mode,
                muteLabel,
                toggleMutePi,
            )
            .addAction(
                android.R.drawable.ic_menu_close_clear_cancel,
                getString(R.string.mic_notif_action_stop),
                stopMicPi,
            )
            .build()
    }

    companion object {
        const val CHANNEL_ID = "rv_mic_session"
        const val NOTIFICATION_ID = 4781

        const val ACTION_START_OR_UPDATE = "com.remoteview.client.action.MIC_FGS_START_OR_UPDATE"
        const val ACTION_STOP_SERVICE = "com.remoteview.client.action.MIC_FGS_STOP"
        const val ACTION_TOGGLE_MUTE = "com.remoteview.client.action.MIC_TOGGLE_MUTE"
        const val ACTION_STOP_MIC = "com.remoteview.client.action.MIC_STOP"

        private const val EXTRA_MUTED = "muted"
        private const val EXTRA_PAUSED_BY_OS = "paused_by_os"
        private const val EXTRA_IS_HEADSET = "is_headset"

        private const val REQ_OPEN_APP = 100
        private const val REQ_TOGGLE_MUTE = 101
        private const val REQ_STOP_MIC = 102

        private val runningFlag = AtomicBoolean(false)
        val isRunning: Boolean get() = runningFlag.get()

        @Volatile var actionListener: ActionListener? = null

        /**
         * Khởi động hoặc cập nhật Foreground Service.
         * Tuân thủ While-In-Use (Android 14–17): chỉ gọi `startForegroundService` lần đầu khi
         * [isActivityResumed] là `true`. Nếu service đã chạy sẵn thì vẫn cập nhật được thông báo.
         */
        fun startOrUpdate(
            context: Context,
            isActivityResumed: Boolean,
            muted: Boolean,
            pausedByOs: Boolean,
            isHeadset: Boolean,
        ): Boolean {
            if (!isRunning && !isActivityResumed) {
                RvLog.w("fgs: bỏ qua startForegroundService vì MainActivity chưa ở tiền cảnh (While-In-Use)")
                return false
            }
            val intent = Intent(context.applicationContext, RemoteViewSessionService::class.java).apply {
                action = ACTION_START_OR_UPDATE
                putExtra(EXTRA_MUTED, muted)
                putExtra(EXTRA_PAUSED_BY_OS, pausedByOs)
                putExtra(EXTRA_IS_HEADSET, isHeadset)
            }
            return try {
                if (isRunning) {
                    context.applicationContext.startService(intent)
                } else {
                    ContextCompat.startForegroundService(context.applicationContext, intent)
                }
                true
            } catch (t: Throwable) {
                RvLog.w("fgs: không thể khởi động RemoteViewSessionService (${t.javaClass.simpleName}: ${t.message})")
                false
            }
        }

        fun stop(context: Context) {
            if (!isRunning) return
            val intent = Intent(context.applicationContext, RemoteViewSessionService::class.java).apply {
                action = ACTION_STOP_SERVICE
            }
            runCatching { context.applicationContext.startService(intent) }
                .onFailure { runCatching { context.applicationContext.stopService(intent) } }
        }
    }
}
