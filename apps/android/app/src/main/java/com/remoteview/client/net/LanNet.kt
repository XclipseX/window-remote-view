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
     * Danh sách các [Network] ứng viên có Internet theo thứ tự ưu tiên:
     * 1. `activeNetwork` đã xác thực (tôn trọng VPN/mạng mặc định hệ thống, tránh lỗi ENONET khi đi vòng VPN),
     * 2. Các mạng đã xác thực khác (VPN -> Wi-Fi/Ethernet -> 4G/5G),
     * 3. `activeNetwork` có INTERNET (chưa gắn VALIDATED),
     * 4. Các mạng INTERNET còn lại (lọc bỏ mạng restricted/suspended như IMS/MMS).
     */
    @SuppressLint("MissingPermission")
    fun candidateInternetNetworks(ctx: Context): List<Network> {
        return try {
            val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            val active = cm.activeNetwork
            val bound = cm.boundNetworkForProcess
            fun isUsable(n: Network): NetworkCapabilities? {
                val caps = cm.getNetworkCapabilities(n) ?: return null
                if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) return null
                if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)) return null
                if (Build.VERSION.SDK_INT >= 28 &&
                    !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_SUSPENDED)
                ) return null
                return caps
            }
            fun score(n: Network, caps: NetworkCapabilities): Int {
                val validated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                val isVpn = caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                val isWifiOrEth = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                val isActive = n == active
                // Nếu tiến trình đang bind vào một mạng khác activeNetwork (thường là Wi-Fi LAN offline),
                // hạ ưu tiên mạng đó khi nó không phải activeNetwork và chưa VALIDATED.
                val isOfflineBound = (n == bound && n != active && !validated)
                return when {
                    isActive && validated -> 0
                    validated && isVpn -> 1
                    validated && isWifiOrEth -> 2
                    validated -> 3
                    isActive -> 4
                    !isOfflineBound && isVpn -> 5
                    !isOfflineBound && isWifiOrEth -> 6
                    !isOfflineBound -> 7
                    else -> 8
                }
            }
            val scored = mutableListOf<Pair<Int, Network>>()
            val seen = HashSet<Network>()
            val all = buildList {
                if (active != null) add(active)
                addAll(cm.allNetworks)
            }
            for (n in all) {
                if (!seen.add(n)) continue
                val caps = isUsable(n) ?: continue
                scored += score(n, caps) to n
            }
            scored.sortBy { it.first }
            scored.map { it.second }
        } catch (_: Throwable) {
            emptyList()
        }
    }

    /** Chọn mạng có Internet tốt nhất (ứng viên đầu tiên của [candidateInternetNetworks]). */
    fun findInternetNetwork(ctx: Context): Network? = candidateInternetNetworks(ctx).firstOrNull()

    private fun openWithRedirects(
        net: Network?,
        url: String,
        configure: (HttpURLConnection) -> Unit,
    ): HttpURLConnection {
        var cur = URL(url)
        for (hop in 0..5) {
            val conn = ((net?.openConnection(cur) ?: cur.openConnection()) as HttpURLConnection).apply {
                instanceFollowRedirects = false
                configure(this)
            }
            try {
                val code = conn.responseCode
                if (code in listOf(301, 302, 303, 307, 308)) {
                    val loc = conn.getHeaderField("Location")
                    conn.disconnect()
                    if (loc.isNullOrBlank()) throw IOException("HTTP $code (thiếu Location)")
                    cur = URL(cur, loc)
                    continue
                }
                return conn
            } catch (e: Throwable) {
                conn.disconnect()
                throw e
            }
        }
        throw IOException("Quá nhiều chuyển hướng HTTP")
    }

    /**
     * Mở [HttpURLConnection] đi qua mạng có Internet thật (không ảnh hưởng [bindProcessToNetwork] của phiên LAN)
     * và tự thử lần lượt các mạng ứng viên nếu mạng trước báo lỗi (vd. ENONET / DNS khi có VPN hoặc Wi-Fi LAN offline).
     */
    fun openInternetConnection(
        ctx: Context?,
        url: String,
        configure: (HttpURLConnection) -> Unit,
    ): HttpURLConnection {
        val candidates: List<Network?> = if (ctx != null) {
            val nets = candidateInternetNetworks(ctx)
            if (nets.isEmpty()) listOf(null) else nets + listOf(null)
        } else {
            listOf(null)
        }
        var lastErr: Throwable? = null
        for ((idx, net) in candidates.withIndex()) {
            try {
                return openWithRedirects(net, url, configure)
            } catch (e: IOException) {
                lastErr = e
                if (idx + 1 < candidates.size) {
                    RvLog.w("Internet(${net ?: "mặc định"}) lỗi ${e.javaClass.simpleName}: ${e.message} -> thử mạng kế tiếp")
                }
            }
        }
        throw (lastErr ?: IOException("Không có kết nối Internet"))
    }

    /** Bỏ gắn mạng (khi thoát app). */
    fun unbind(ctx: Context) {
        try {
            (ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager).bindProcessToNetwork(null)
        } catch (_: Throwable) {}
    }
}
