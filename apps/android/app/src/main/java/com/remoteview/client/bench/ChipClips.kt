package com.remoteview.client.bench

import android.content.Context
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES20
import android.util.Log
import android.view.Surface
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder

// UNBUILT: chưa biên dịch.

private const val TAG = "RvChipClip"

/**
 * Clip thử cho "Giới hạn chip": vẽ mẫu chuyển động mạnh (gradient trôi + vạch giống chữ cuộn + dải nhiễu)
 * bằng OpenGL ES vào Surface đầu vào của encoder phần cứng. Lưu cache trong filesDir/chipclips.
 */
object ChipClips {
    const val FPS = 60
    const val SECONDS = 3
    private const val MAGIC = 0x52564331 // "RVC1"

    private fun cacheFile(ctx: Context, mime: String, w: Int, h: Int): File {
        val dir = File(ctx.filesDir, "chipclips").also { it.mkdirs() }
        return File(dir, mime.replace('/', '_') + "_${w}x$h.rvclip")
    }

    fun clearCache(ctx: Context) {
        File(ctx.filesDir, "chipclips").listFiles()?.forEach { it.delete() }
    }

    /** Encoder phần cứng hỗ trợ mime + kích thước (null nếu không có). */
    fun encoderFor(mime: String, w: Int, h: Int): MediaCodecInfo? =
        MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .filter { it.isEncoder && BenchDevice.isHardware(it) && it.supportedTypes.any { t -> t.equals(mime, true) } }
            .firstOrNull {
                runCatching { it.getCapabilitiesForType(mime).videoCapabilities.isSizeSupported(w, h) }.getOrDefault(false)
            }

    fun getOrCreate(
        ctx: Context, mime: String, w: Int, h: Int,
        progress: (String) -> Unit, cancelled: () -> Boolean,
    ): Clip {
        val f = cacheFile(ctx, mime, w, h)
        if (f.exists()) {
            runCatching { return load(f, mime, w, h) }.onFailure { f.delete() }
        }
        val info = encoderFor(mime, w, h)
            ?: throw ClipException("không có encoder phần cứng $mime ${w}x$h")
        progress("Mã hóa clip $mime ${w}x$h bằng ${info.name}...")
        val clip = encode(info, mime, w, h, cancelled)
        runCatching { save(f, clip) }.onFailure { Log.w(TAG, "không lưu được cache: $it"); f.delete() }
        return clip
    }

    private fun save(f: File, c: Clip) {
        DataOutputStream(f.outputStream().buffered(1 shl 20)).use { o ->
            o.writeInt(MAGIC); o.writeInt(c.width); o.writeInt(c.height); o.writeInt(c.fps); o.writeInt(c.bitrateBps)
            o.writeUTF(c.encoderName)
            o.writeInt(c.config.size); o.write(c.config)
            o.writeInt(c.frames.size)
            for (i in c.frames.indices) {
                o.writeBoolean(c.keys[i]); o.writeInt(c.frames[i].size); o.write(c.frames[i])
            }
        }
    }

    private fun load(f: File, mime: String, w: Int, h: Int): Clip =
        DataInputStream(f.inputStream().buffered(1 shl 20)).use { i ->
            require(i.readInt() == MAGIC)
            require(i.readInt() == w && i.readInt() == h)
            val fps = i.readInt(); val br = i.readInt(); val enc = i.readUTF()
            val config = ByteArray(i.readInt()).also { i.readFully(it) }
            val n = i.readInt()
            val keys = BooleanArray(n)
            val frames = Array(n) { k ->
                keys[k] = i.readBoolean()
                ByteArray(i.readInt()).also { b -> i.readFully(b) }
            }
            Clip(mime, w, h, fps, br, enc, config, frames, keys)
        }

    private fun encode(info: MediaCodecInfo, mime: String, w: Int, h: Int, cancelled: () -> Boolean): Clip {
        val caps = info.getCapabilitiesForType(mime)
        val vc = caps.videoCapabilities
        // ~0.25 bit/pixel/khung, kẹp theo giới hạn của encoder và 300 Mbps: bitrate cao để decoder phải làm việc thật.
        var bitrate = (w.toLong() * h * FPS / 4).coerceAtMost(300_000_000L)
        if (vc != null) bitrate = bitrate.coerceIn(vc.bitrateRange.lower.toLong(), vc.bitrateRange.upper.toLong())
        val fmt = MediaFormat.createVideoFormat(mime, w, h)
        fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
        fmt.setInteger(MediaFormat.KEY_BIT_RATE, bitrate.toInt())
        fmt.setInteger(MediaFormat.KEY_FRAME_RATE, FPS)
        fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2) // IDR mỗi 2 giây
        fmt.setInteger("max-bframes", 0)
        val ec = caps.encoderCapabilities
        if (ec != null) {
            fmt.setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                if (ec.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR))
                    MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                else MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR,
            )
        }
        val total = FPS * SECONDS
        val frames = ArrayList<ByteArray>(total)
        val keys = ArrayList<Boolean>(total)
        var config = ByteArray(0)
        var codec: MediaCodec? = null
        var gl: EncoderGl? = null
        try {
            val c = MediaCodec.createByCodecName(info.name)
            codec = c
            c.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            val inSurface = c.createInputSurface()
            c.start()
            gl = EncoderGl(inSurface, w, h)
            val bi = MediaCodec.BufferInfo()
            var lastProgress = System.currentTimeMillis()

            fun drain(timeoutUs: Long): Boolean { // true khi gặp EOS
                while (true) {
                    val oi = c.dequeueOutputBuffer(bi, timeoutUs)
                    if (oi < 0) return false
                    lastProgress = System.currentTimeMillis()
                    val buf = c.getOutputBuffer(oi)
                    if (buf != null && bi.size > 0) {
                        buf.position(bi.offset); buf.limit(bi.offset + bi.size)
                        val bytes = ByteArray(bi.size); buf.get(bytes)
                        if (bi.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) config += bytes
                        else {
                            keys.add(bi.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0 || frames.isEmpty())
                            frames.add(bytes)
                        }
                    }
                    c.releaseOutputBuffer(oi, false)
                    if (bi.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) return true
                }
            }

            for (i in 0 until total) {
                if (cancelled()) throw ClipException("Đã hủy.")
                if (System.currentTimeMillis() - lastProgress > 20_000) throw IllegalStateException("encoder treo")
                gl.draw(i, i * 1_000_000_000L / FPS)
                drain(0)
            }
            c.signalEndOfInputStream()
            val deadline = System.currentTimeMillis() + 20_000
            while (!drain(5000) && System.currentTimeMillis() < deadline) { if (cancelled()) throw ClipException("Đã hủy.") }
        } finally {
            runCatching { gl?.release() }
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
        }
        if (frames.size < FPS) throw IllegalStateException("encoder chỉ ra ${frames.size} khung")
        Log.i(TAG, "Clip ${info.name} $mime ${w}x$h: ${frames.size} khung, ${frames.sumOf { it.size } / 1024} KiB")
        return Clip(mime, w, h, FPS, bitrate.toInt(), info.name, config, frames.toTypedArray(), keys.toBooleanArray())
    }
}

/** EGL + GLES2 tối thiểu: vẽ một tam giác phủ kín vào Surface của encoder. */
private class EncoderGl(surface: Surface, private val w: Int, private val h: Int) {
    private var dpy: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var ctx: EGLContext = EGL14.EGL_NO_CONTEXT
    private var srf: EGLSurface = EGL14.EGL_NO_SURFACE
    private var prog = 0
    private var uT = 0
    private var uRes = 0
    private val verts: ByteBuffer = ByteBuffer.allocateDirect(6 * 4).order(ByteOrder.nativeOrder()).also {
        it.asFloatBuffer().put(floatArrayOf(-1f, -1f, 3f, -1f, -1f, 3f))
    }

    init {
        dpy = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        val ver = IntArray(2)
        check(EGL14.eglInitialize(dpy, ver, 0, ver, 1)) { "eglInitialize" }
        val attrs = intArrayOf(
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            0x3142, 1, // EGL_RECORDABLE_ANDROID
            EGL14.EGL_NONE,
        )
        val cfgs = arrayOfNulls<EGLConfig>(1)
        val n = IntArray(1)
        check(EGL14.eglChooseConfig(dpy, attrs, 0, cfgs, 0, 1, n, 0) && n[0] > 0) { "eglChooseConfig" }
        ctx = EGL14.eglCreateContext(dpy, cfgs[0], EGL14.EGL_NO_CONTEXT, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0)
        srf = EGL14.eglCreateWindowSurface(dpy, cfgs[0], surface, intArrayOf(EGL14.EGL_NONE), 0)
        check(EGL14.eglMakeCurrent(dpy, srf, srf, ctx)) { "eglMakeCurrent" }
        prog = link(VS, FS)
        uT = GLES20.glGetUniformLocation(prog, "uT")
        uRes = GLES20.glGetUniformLocation(prog, "uRes")
        GLES20.glViewport(0, 0, w, h)
    }

    fun draw(frame: Int, ptsNs: Long) {
        GLES20.glUseProgram(prog)
        GLES20.glUniform1f(uT, frame.toFloat())
        GLES20.glUniform2f(uRes, w.toFloat(), h.toFloat())
        verts.position(0)
        GLES20.glEnableVertexAttribArray(0)
        GLES20.glVertexAttribPointer(0, 2, GLES20.GL_FLOAT, false, 0, verts)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLES, 0, 3)
        EGLExt.eglPresentationTimeANDROID(dpy, srf, ptsNs)
        EGL14.eglSwapBuffers(dpy, srf)
    }

    fun release() {
        if (dpy != EGL14.EGL_NO_DISPLAY) {
            EGL14.eglMakeCurrent(dpy, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (srf != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(dpy, srf)
            if (ctx != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(dpy, ctx)
            EGL14.eglReleaseThread()
            EGL14.eglTerminate(dpy)
        }
        dpy = EGL14.EGL_NO_DISPLAY
    }

    private fun link(vs: String, fs: String): Int {
        fun sh(type: Int, src: String): Int {
            val s = GLES20.glCreateShader(type)
            GLES20.glShaderSource(s, src); GLES20.glCompileShader(s)
            val ok = IntArray(1)
            GLES20.glGetShaderiv(s, GLES20.GL_COMPILE_STATUS, ok, 0)
            check(ok[0] != 0) { "shader: " + GLES20.glGetShaderInfoLog(s) }
            return s
        }
        val p = GLES20.glCreateProgram()
        GLES20.glAttachShader(p, sh(GLES20.GL_VERTEX_SHADER, vs))
        GLES20.glAttachShader(p, sh(GLES20.GL_FRAGMENT_SHADER, fs))
        GLES20.glBindAttribLocation(p, 0, "aPos")
        GLES20.glLinkProgram(p)
        val ok = IntArray(1)
        GLES20.glGetProgramiv(p, GLES20.GL_LINK_STATUS, ok, 0)
        check(ok[0] != 0) { "link: " + GLES20.glGetProgramInfoLog(p) }
        return p
    }

    companion object {
        private const val VS = "attribute vec2 aPos; varying vec2 vUv; void main(){ vUv = aPos*0.5+0.5; gl_Position = vec4(aPos,0.0,1.0); }"
        private const val FS = """
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
varying vec2 vUv;
uniform float uT;
uniform vec2 uRes;
float hash(vec2 p){ return fract(sin(dot(p, vec2(12.9898,78.233)))*43758.5453); }
void main(){
  vec2 p = vUv * uRes;
  vec3 col = 0.5 + 0.5*cos(6.2831*(vUv.x*1.5 + vUv.y*0.7 + uT*0.013) + vec3(0.0,2.0,4.0));
  float ry = (p.y + uT*7.0) / 18.0;
  float row = floor(ry);
  float seg = floor((p.x + uT*(3.0 + 9.0*hash(vec2(row,3.0)))) / (6.0 + 22.0*hash(vec2(row,9.0))));
  float bar = step(0.45, hash(vec2(seg,row)));
  float inRow = step(fract(ry), 0.62);
  col = mix(col, vec3(bar*0.95), inRow*0.85);
  float nb = step(abs(vUv.y - fract(uT*0.01)), 0.12);
  col += nb*(hash(p + uT) - 0.5)*0.5;
  gl_FragColor = vec4(col, 1.0);
}
"""
    }
}
