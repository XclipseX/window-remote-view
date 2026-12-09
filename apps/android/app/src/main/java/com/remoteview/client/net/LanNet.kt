package com.remoteview.client.net

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.ContextCompat
import com.remoteview.client.RvLog
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

/**
 * Hỗ trợ Wi-Fi/LAN: chọn đúng [Network] cho socket UDP và kiểm tra quyền mạng nội bộ.
 *
 * Lý do: khi Wi-Fi không có Internet (hotspot, router offline, captive portal) hoặc Samsung "tự chuyển sang dữ liệu
 * di động", mạng mặc định là di động và socket tạo ra sẽ đi qua đó -> không tới được 192.168.x.x. Socket tạo SAU
 * [ConnectivityManager.bindProcessToNetwork] được gắn vĩnh viễn vào mạng đó.
 */
object LanNet {
    const val NEARBY = Manifest.permission.NEARBY_WIFI_DEVICES
    const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"

    /** Quyền còn thiếu (theo bản Android hiện tại). */
    fun missingPermissions(ctx: Context): List<String> {
        val out = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(ctx, NEARBY) != PackageManager.PERMISSION_GRANTED
        ) out += NEARBY
        if (Build.VERSION.SDK_INT >= 36 &&
            ContextCompat.checkSelfPermission(ctx, LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED
        ) out += LOCAL_NETWORK
        return out
    }

    fun logPermissions(ctx: Context, where: String) {
        val miss = missingPermissions(ctx)
        RvLog.i("quyền mạng ($where): sdk=${Build.VERSION.SDK_INT} thiếu=${if (miss.isEmpty()) "không" else miss.joinToString()}")
    }

    /** Gợi ý hiển thị cho người dùng khi kết nối LAN thất bại mà quyền còn thiếu; null nếu không thiếu quyền. */
    fun permissionHint(ctx: Context): String? {
        val miss = missingPermissions(ctx)
        if (miss.isEmpty()) return null
        return "Ứng dụng chưa được cấp quyền " +
            miss.joinToString(" và ") { if (it == LOCAL_NETWORK) "\"Mạng nội bộ\"" else "\"Thiết bị ở gần\"" } +
            ". Mở Cài đặt > Ứng dụng > RemoteView > Quyền và cho phép, rồi thử lại."
    }

    fun appSettingsIntent(ctx: Context): Intent =
        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", ctx.packageName, null))
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)

    private fun v4Subnet(lp: android.net.LinkProperties?): List<Pair<Int, Int>> {
        val out = mutableListOf<Pair<Int, Int>>()
        for (la in lp?.linkAddresses.orEmpty()) {
            val b = la.address.address
            if (b.size != 4) continue
            val ip = ((b[0].toInt() and 255) shl 24) or ((b[1].toInt() and 255) shl 16) or
                ((b[2].toInt() and 255) shl 8) or (b[3].toInt() and 255)
            out += ip to la.prefixLength
        }
        return out
    }

    private fun parseV4(host: String): Int? {
        val p = host.split('.')
        if (p.size != 4) return null
        var ip = 0
        for (x in p) ip = (ip shl 8) or ((x.toIntOrNull() ?: return null) and 255)
        return ip
    }

    /**
     * Gắn tiến trình vào mạng Wi-Fi/Ethernet để socket UDP tạo sau đó đi đúng đường.
     * [targetHost] (IPv4 của laptop) -> chọn mạng cùng subnet với laptop; null -> Wi-Fi/Ethernet bất kỳ nếu nó không
     * phải mạng mặc định. Trả về mô tả để ghi log.
     */
    @SuppressLint("MissingPermission")
    fun bindForLan(ctx: Context, targetHost: String?): String {
        return try {
            val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            val active: Network? = cm.activeNetwork
            val target = targetHost?.let { parseV4(it) }
            var pick: Network? = null
            var how = ""
            for (n in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(n) ?: continue
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) &&
                    !caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                ) continue
                if (target != null) {
                    val hit = v4Subnet(cm.getLinkProperties(n)).any { (ip, pl) ->
                        pl in 1..32 && ((ip xor target) ushr (32 - pl)) == 0
                    }
                    if (hit) { pick = n; how = "cùng subnet với $targetHost"; break }
                } else if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                ) {
                    pick = n; how = "Wi-Fi/Ethernet"; break
                }
            }
            when {
                pick == null -> "không tìm thấy mạng Wi-Fi/Ethernet cùng subnet (mặc định=$active), giữ nguyên"
                pick == active -> "mạng $how đã là mạng mặc định"
                else -> {
                    val ok = cm.bindProcessToNetwork(pick)
                    "gắn tiến trình vào mạng $how ($pick), mặc định=$active, ok=$ok"
                }
            }
        } catch (t: Throwable) {
            "bindForLan lỗi: ${t.javaClass.simpleName}: ${t.message}"
        }
    }

    /**
     * Chọn mạng có Internet thật (ưu tiên Wi-Fi/Ethernet đã xác thực Internet, sau đó 4G/5G đã xác thực).
     * Dùng cho kiểm tra/tải cập nhật để không bị kẹt DNS khi tiến trình đang [bindForLan] vào Wi-Fi nội bộ không có Internet.
     */
    @SuppressLint("MissingPermission")
    fun findInternetNetwork(ctx: Context): Network? {
        return try {
            val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            var wifiValidated: Network? = null
            var otherValidated: Network? = null
            var anyInternet: Network? = null
            for (n in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(n) ?: continue
                if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) continue
                if (anyInternet == null) anyInternet = n
                if (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                    if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                        caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                    ) {
                        wifiValidated = n
                        break
                    } else if (otherValidated == null) {
                        otherValidated = n
                    }
                }
            }
            wifiValidated ?: otherValidated ?: anyInternet
        } catch (_: Throwable) {
            null
        }
    }

    /**
     * Mở [HttpURLConnection] đi qua mạng có Internet thật (không ảnh hưởng [bindProcessToNetwork] của phiên LAN)
     * và tự theo redirect (301/302/303/307/308) trên đúng [Network] đó để tránh rơi về Wi-Fi nội bộ ở bước tải APK.
     */
    fun openInternetConnection(
        ctx: Context?,
        url: String,
        configure: (HttpURLConnection) -> Unit,
    ): HttpURLConnection {
        val net = ctx?.let { findInternetNetwork(it) }
        var cur = URL(url)
        for (hop in 0..5) {
            val conn = ((net?.openConnection(cur) ?: cur.openConnection()) as HttpURLConnection).apply {
                instanceFollowRedirects = false
                configure(this)
            }
            val code = conn.responseCode
            if (code in listOf(301, 302, 303, 307, 308)) {
                val loc = conn.getHeaderField("Location")
                conn.disconnect()
                if (loc.isNullOrBlank()) throw IOException("HTTP $code (thiếu Location)")
                cur = URL(cur, loc)
                continue
            }
            return conn
        }
        throw IOException("Quá nhiều chuyển hướng HTTP")
    }

    /** Bỏ gắn mạng (khi thoát app). */
    fun unbind(ctx: Context) {
        try {
            (ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager).bindProcessToNetwork(null)
        } catch (_: Throwable) {}
    }
}
