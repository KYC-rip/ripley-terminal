package run.ripley.terminal

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.WallpaperManager
import android.app.role.RoleManager
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.drawable.Drawable
import android.net.Uri
import android.os.Build
import android.os.CancellationSignal
import android.os.PersistableBundle
import android.os.PowerManager
import android.provider.Settings
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import androidx.activity.result.ActivityResult
import androidx.biometric.BiometricManager
import androidx.core.app.ActivityCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.ByteArrayOutputStream
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.SecureRandom
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import android.os.Handler
import android.os.Looper
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

@InvokeArg class ClipboardArgs { lateinit var text: String }
@InvokeArg class BrowserArgs { lateinit var url: String }
@InvokeArg class ExportArgs { lateinit var name: String; lateinit var base64: String; var mime: String = "application/octet-stream" }
@InvokeArg class SecureScreenArgs { var enabled: Boolean = false }
@InvokeArg class SystemBarsArgs { var light: Boolean = false }
@InvokeArg class SystemWallpaperArgs {
  lateinit var filePath: String
  var fit: String = "cover"
  var baseColor: String = "#080B14"
  var target: String = "lock"
  var deleteAfter: Boolean = false
}
@InvokeArg class AppIconArgs { lateinit var iconId: String }
@InvokeArg class ProxyArgs { var proxyUrl: String? = null }
@InvokeArg class PinShortcutArgs {
  lateinit var appId: String
  lateinit var label: String
  var iconBase64: String? = null
}
@InvokeArg class EmbedOpenArgs {
  lateinit var url: String
  var x: Double = 0.0
  var y: Double = 0.0
  var w: Double = 360.0
  var h: Double = 600.0
  var bg: String? = null
  var zoom: Double? = null
  var allowOnion: Boolean = false
  var tabId: String? = null
}
@InvokeArg class EmbedBoundsArgs {
  var x: Double = 0.0
  var y: Double = 0.0
  var w: Double = 360.0
  var h: Double = 600.0
  var tabId: String? = null
}
@InvokeArg class EmbedNavArgs {
  lateinit var url: String
  var allowOnion: Boolean = false
  var tabId: String? = null
}
@InvokeArg class EmbedVisibleArgs {
  var visible: Boolean = true
  var tabId: String? = null
}
@InvokeArg class EmbedZoomArgs {
  var zoom: Double = 1.0
  var tabId: String? = null
}
@InvokeArg class EmbedFindArgs {
  var query: String = ""
  var backwards: Boolean = false
  var tabId: String? = null
}
@InvokeArg class EmbedTabArg {
  var tabId: String? = null
}
@InvokeArg class EmbedHistoryArgs {
  lateinit var action: String
  var tabId: String? = null
}
@InvokeArg class XappOpenArgs {
  lateinit var url: String
  var script: String? = null
  var x: Double = 0.0
  var y: Double = 0.0
  var w: Double = 360.0
  var h: Double = 600.0
  var bg: String? = null
  var zoom: Double? = null
}
@InvokeArg class NotificationKeyArgs { lateinit var key: String }
@InvokeArg class XappNavArgs { lateinit var url: String }
@InvokeArg class XappHistoryArgs { lateinit var action: String }
@InvokeArg class XappEvalArgs { lateinit var js: String }
@InvokeArg class BioSealArgs {
  lateinit var secretBase64: String
  var title: String = "Biometric unlock"
  var subtitle: String? = null
}
@InvokeArg class BioUnsealArgs {
  lateinit var ivBase64: String
  lateinit var ctBase64: String
  var title: String = "Unlock"
  var subtitle: String? = null
}
@InvokeArg class ShareArgs {
  var title: String? = null
  var text: String? = null
  var url: String? = null
  var fileName: String? = null
  var fileBase64: String? = null
  var mime: String? = null
}
@InvokeArg class OpenXmradarArgs {
  var url: String? = null
}
@InvokeArg class HomeLauncherArgs {
  var enabled: Boolean = true
  var promptDefault: Boolean = true
}
@InvokeArg class AndroidSettingsArgs {
  var target: String = "settings"
}
@InvokeArg class AppSettingsArgs {
  var target: String? = null
}
@InvokeArg class LaunchDeviceAppArgs {
  lateinit var packageName: String
  var activityName: String? = null
}
@InvokeArg class LockScreenPrefsArgs {
  var takeover: Boolean = false
  var relyOnAndroidLock: Boolean = true
}

@TauriPlugin
class NativeIoPlugin(private val activity: Activity) : Plugin(activity) {
  companion object {
    private const val KEYSTORE_ALIAS = "ripley_watch_key_v1"
    private const val BIO_KEYSTORE_ALIAS = "ripley_bio_unlock_v1"
    private const val PREFS_NAME = "ripley_keystore_watch_v1"
    private const val PREF_CT = "watch_root_ct"
    private const val PREF_IV = "watch_root_iv"
    private const val BG_PREFS_NAME = "ripley_bg_prefs_v1"
    private const val PREF_NOTIF_ASKED = "notif_perm_requested_v1"
    private const val REQ_POST_NOTIFICATIONS = 0x524E
    private val AGGRESSIVE_OEM_BRANDS = listOf(
      "xiaomi", "redmi", "poco",
      "huawei", "honor",
      "oppo", "oneplus", "realme",
      "vivo", "iqoo",
      "samsung",
      "meizu",
      "asus",
      "tecno", "infinix"
    )
    private val XMRADAR_PACKAGES = listOf("rip.kyc.xmradar", "rip.kyc.xmradar.debug")
    private val appIconCache = ConcurrentHashMap<String, String>()
    private val activityResultInFlight = AtomicBoolean(false)

    @Volatile
    private var pendingIconTarget: LauncherIcons.Entry? = null

    @Volatile
    private var activeBioCancel: CancellationSignal? = null

    @Volatile
    private var activeBioFinish: ((JSObject) -> Unit)? = null

    /** Cancel any in-flight BiometricPrompt when MainActivity stops/destroys so Lock.tsx
     *  never stays stuck in bioBusy after an interrupted Keyguard/app transition. */
    fun cancelActiveBiometric() {
      val c = activeBioCancel
      val f = activeBioFinish
      activeBioCancel = null
      activeBioFinish = null
      try { c?.cancel() } catch (_: Exception) { }
      try { f?.invoke(JSObject().put("status", "cancelled")) } catch (_: Exception) { }
    }

    fun activeOrPendingIcon(context: Context): LauncherIcons.Entry =
      pendingIconTarget ?: LauncherIcons.currentActiveEntry(context)

    /** Apply any queued launcher alias flip once the activity stops (user goes Home or
     *  switches apps). Disabling the currently running launcher alias while in the foreground
     *  causes Android 14/15 to kill the process the instant a permission dialog pauses it. */
    fun flushPendingAppIcon(context: Context) {
      val target = pendingIconTarget ?: return
      pendingIconTarget = null
      try {
        val pm = context.packageManager
        val pkg = context.packageName
        val targetCn = ComponentName(pkg, target.aliasClass)
        pm.setComponentEnabledSetting(
          targetCn,
          PackageManager.COMPONENT_ENABLED_STATE_ENABLED,
          PackageManager.DONT_KILL_APP
        )
        for (entry in LauncherIcons.ALL) {
          if (entry.id == target.id) continue
          val cn = ComponentName(pkg, entry.aliasClass)
          val st = pm.getComponentEnabledSetting(cn)
          val isImplicitlyDisabled = st == PackageManager.COMPONENT_ENABLED_STATE_DEFAULT && entry.id != LauncherIcons.DEFAULT_ID
          if (st != PackageManager.COMPONENT_ENABLED_STATE_DISABLED && !isImplicitlyDisabled) {
            pm.setComponentEnabledSetting(
              cn,
              PackageManager.COMPONENT_ENABLED_STATE_DISABLED,
              PackageManager.DONT_KILL_APP
            )
          }
        }
      } catch (_: Exception) { }
    }
  }

  private val ioExecutor = Executors.newSingleThreadExecutor()

  // Notifications are polled on their own worker thread so a heavy notification
  // snapshot (RosNotificationListener.snapshotJson) never serializes ahead of the
  // app-list call on ioExecutor. Before this split, DeviceAppsGrid's mount-time
  // subscribeDeviceNotices()->refreshDeviceNotices()->android_list_device_notifications
  // occupied the single ioExecutor and delayed android_list_device_apps by 6.7-21.4s.
  private val notifyExecutor = Executors.newSingleThreadExecutor()
  private val mainHandler = Handler(Looper.getMainLooper())

  private fun mainActivity(): MainActivity? =
    MainActivity.currentInstance()
      ?: (activity as? MainActivity)?.takeIf { !it.isDestroyed && !it.isFinishing }

  private fun hostActivity(): Activity = mainActivity() ?: activity

  @Command fun readClipboard(invoke: Invoke) {
    try {
      val clipboard = activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
      val text = clipboard.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text?.toString() ?: ""
      require(text.length <= 65536) { "Clipboard exceeds 64 KiB text limit" }
      invoke.resolve(JSObject().put("text", text))
    } catch (e: Exception) { invoke.reject(e.message ?: "Clipboard read failed") }
  }

  @Command fun writeClipboard(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(ClipboardArgs::class.java)
      require(a.text.length <= 65536) { "Clipboard exceeds 64 KiB text limit" }
      val clip = ClipData.newPlainText("RipleyOS", a.text)
      if (Build.VERSION.SDK_INT >= 24) {
        clip.description.extras = PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", true) }
      }
      (activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager).setPrimaryClip(clip)
      invoke.resolve(JSObject().put("written", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Clipboard write failed") }
  }

  @Command fun setSecureScreen(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(SecureScreenArgs::class.java)
      val act = mainActivity()
      if (act == null) { invoke.reject("no MainActivity for setSecureScreen"); return }
      act.setSecureScreen(a.enabled)
      invoke.resolve(JSObject().put("enabled", a.enabled))
    } catch (e: Exception) { invoke.reject(e.message ?: "Secure screen update failed") }
  }

  @Command fun setSystemBars(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(SystemBarsArgs::class.java)
      mainActivity()?.setSystemBars(a.light)
      invoke.resolve(JSObject().put("light", a.light))
    } catch (e: Exception) { invoke.reject(e.message ?: "System bars update failed") }
  }

  @Command fun setImmersiveStatusBar(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(SecureScreenArgs::class.java)
      mainActivity()?.setImmersiveStatusBar(a.enabled)
      invoke.resolve(JSObject().put("enabled", a.enabled))
    } catch (e: Exception) { invoke.reject(e.message ?: "Immersive status bar update failed") }
  }

  @Command fun getDeviceStatus(invoke: Invoke) {
    try {
      val json = mainActivity()?.deviceStatusJson()
      val out = JSObject()
      if (json != null) {
        out.put("batteryLevel", json.optInt("batteryLevel", -1))
        out.put("batteryCharging", json.optBoolean("batteryCharging", false))
        out.put("networkType", json.optString("networkType", "none"))
        out.put("wifiLevel", json.optInt("wifiLevel", -1))
        out.put("cellLevel", json.optInt("cellLevel", -1))
        out.put("vpnActive", json.optBoolean("vpnActive", false))
        out.put("immersive", json.optBoolean("immersive", false))
      }
      invoke.resolve(out)
    } catch (e: Exception) { invoke.reject(e.message ?: "Device status failed") }
  }

  private fun currentActiveIconId(): String {
    pendingIconTarget?.let { return it.id }
    val pm = activity.packageManager
    val pkg = activity.packageName
    for (entry in LauncherIcons.ALL) {
      val cn = ComponentName(pkg, entry.aliasClass)
      val state = pm.getComponentEnabledSetting(cn)
      if (state == PackageManager.COMPONENT_ENABLED_STATE_ENABLED) {
        return entry.id
      }
      if (state == PackageManager.COMPONENT_ENABLED_STATE_DEFAULT && entry.id == LauncherIcons.DEFAULT_ID) {
        return entry.id
      }
    }
    return LauncherIcons.DEFAULT_ID
  }

  @Command fun listAppIcons(invoke: Invoke) {
    try {
      val active = currentActiveIconId()
      val arr = org.json.JSONArray()
      for (entry in LauncherIcons.ALL) {
        arr.put(JSObject().put("id", entry.id).put("label", entry.label))
      }
      invoke.resolve(JSObject().put("activeIcon", active).put("icons", arr))
    } catch (e: Exception) { invoke.reject(e.message ?: "Failed to list launcher icons") }
  }

  /** Switch the Android launcher icon & label via <activity-alias>.
   *  Enables the target alias BEFORE disabling others so the app never has zero launcher entries,
   *  and passes DONT_KILL_APP so Tor/Wallet stays alive while the launcher refreshes. */
  @Command fun setAppIcon(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(AppIconArgs::class.java)
      val requested = a.iconId.trim().lowercase()
      val target = LauncherIcons.BY_ID[requested] ?: LauncherIcons.BY_ID.getValue(LauncherIcons.DEFAULT_ID)
      val pm = activity.packageManager
      val pkg = activity.packageName

      val targetCn = ComponentName(pkg, target.aliasClass)
      val targetState = pm.getComponentEnabledSetting(targetCn)
      val alreadySoleActive = (targetState == PackageManager.COMPONENT_ENABLED_STATE_ENABLED ||
        (targetState == PackageManager.COMPONENT_ENABLED_STATE_DEFAULT && target.id == LauncherIcons.DEFAULT_ID)) &&
        LauncherIcons.ALL.all { entry ->
          if (entry.id == target.id) true
          else {
            val st = pm.getComponentEnabledSetting(ComponentName(pkg, entry.aliasClass))
            st == PackageManager.COMPONENT_ENABLED_STATE_DISABLED ||
              (st == PackageManager.COMPONENT_ENABLED_STATE_DEFAULT && entry.id != LauncherIcons.DEFAULT_ID)
          }
        }

      if (alreadySoleActive) {
        pendingIconTarget = null
        LauncherIcons.applyTaskDescription(hostActivity(), target)
        invoke.resolve(JSObject().put("applied", true).put("changed", false).put("activeIcon", target.id))
        return
      }

      // Queue the PackageManager alias swap for MainActivity.onStop() so disabling the
      // currently active alias while foregrounded (or under a permission dialog) never
      // kills the running onboarding session on Android 14/15. Update Recents immediately.
      pendingIconTarget = target
      LauncherIcons.applyTaskDescription(hostActivity(), target)
      invoke.resolve(JSObject().put("applied", true).put("changed", true).put("activeIcon", target.id))
    } catch (e: Exception) { invoke.reject(e.message ?: "App icon switch failed") }
  }

  @Command fun applyProxy(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(ProxyArgs::class.java)
      val host = mainActivity()
      if (host == null) {
        invoke.resolve(JSObject().put("applied", false))
        return
      }
      val done = AtomicBoolean(false)
      val timeout = Runnable {
        if (done.compareAndSet(false, true)) {
          invoke.resolve(JSObject().put("applied", false))
        }
      }
      mainHandler.postDelayed(timeout, 3000)
      host.applyWebViewProxy(a.proxyUrl) { ok ->
        mainHandler.removeCallbacks(timeout)
        if (done.compareAndSet(false, true)) {
          invoke.resolve(JSObject().put("applied", ok))
        }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "Proxy update failed") }
  }

  @Command fun pinShortcut(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(PinShortcutArgs::class.java)
      require(Regex("^[a-z0-9_-]{1,32}$").matches(a.appId)) { "Invalid appId" }
      require(a.label.isNotBlank() && a.label.length <= 64) { "Invalid label" }
      val host = hostActivity()
      if (!ShortcutManagerCompat.isRequestPinShortcutSupported(host)) {
        invoke.reject("Launcher does not support pinned shortcuts")
        return
      }
      val launchIntent = Intent(Intent.ACTION_VIEW, Uri.parse("ripley://solo/${a.appId}"), host, MainActivity::class.java).apply {
        putExtra("ripley_solo_app", a.appId)
        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
      }
      val icon = a.iconBase64?.takeIf { it.isNotBlank() }?.let { b64 ->
        try {
          val bytes = Base64.decode(b64, Base64.DEFAULT)
          BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.let { IconCompat.createWithAdaptiveBitmap(it) }
        } catch (_: Exception) { null }
      } ?: IconCompat.createWithResource(host, R.mipmap.ic_launcher)

      val info = ShortcutInfoCompat.Builder(host, "ros-solo-${a.appId}")
        .setShortLabel(a.label)
        .setLongLabel("${a.label} · RipleyOS")
        .setIcon(icon)
        .setIntent(launchIntent)
        .build()
      mainActivity()?.suppressNextAutoLock = true
      val requested = ShortcutManagerCompat.requestPinShortcut(host, info, null)
      invoke.resolve(JSObject().put("pinned", requested))
    } catch (e: Exception) { invoke.reject(e.message ?: "Pin shortcut failed") }
  }

  /** Hardware-backed Android Keystore wrapper for the regenerable watch-only sync root.
   *  NEVER used for spend vaults (those remain password-portable Argon2id + ChaCha20-Poly1305). */
  @Command fun ensureWatchKey(invoke: Invoke) {
    try {
      val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
      val secretKey = (ks.getKey(KEYSTORE_ALIAS, null) as? SecretKey) ?: run {
        val kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        val spec = KeyGenParameterSpec.Builder(
          KEYSTORE_ALIAS,
          KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
          .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
          .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
          .setKeySize(256)
          .apply { if (Build.VERSION.SDK_INT >= 28) setUnlockedDeviceRequired(true) }
          .build()
        kg.init(spec)
        kg.generateKey()
      }
      val prefs = activity.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      val existingCt = prefs.getString(PREF_CT, null)
      val existingIv = prefs.getString(PREF_IV, null)
      var rawKey: ByteArray? = null
      if (existingCt != null && existingIv != null) {
        try {
          val cipher = Cipher.getInstance("AES/GCM/NoPadding")
          cipher.init(Cipher.DECRYPT_MODE, secretKey, GCMParameterSpec(128, Base64.decode(existingIv, Base64.NO_WRAP)))
          val decrypted = cipher.doFinal(Base64.decode(existingCt, Base64.NO_WRAP))
          if (decrypted.size == 32) {
            rawKey = decrypted
          }
        } catch (_: GeneralSecurityException) {
          // Keystore key was invalidated or reset; clear stale ciphertext and regenerate the
          // watch root below (watch files are regenerable from the wallet on next unlock).
          prefs.edit().remove(PREF_CT).remove(PREF_IV).apply()
        } catch (_: IllegalArgumentException) {
          prefs.edit().remove(PREF_CT).remove(PREF_IV).apply()
        }
      }
      if (rawKey == null) {
        val fresh = ByteArray(32).also { SecureRandom().nextBytes(it) }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, secretKey)
        val ct = cipher.doFinal(fresh)
        prefs.edit()
          .putString(PREF_CT, Base64.encodeToString(ct, Base64.NO_WRAP))
          .putString(PREF_IV, Base64.encodeToString(cipher.iv, Base64.NO_WRAP))
          .apply()
        rawKey = fresh
      }
      invoke.resolve(JSObject().put("keyBase64", Base64.encodeToString(rawKey, Base64.NO_WRAP)))
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Android Keystore unavailable")
    }
  }

  @Command fun openExternalUrl(invoke: Invoke) {
    try {
      val args = invoke.parseArgs(BrowserArgs::class.java)
      val u = Uri.parse(args.url)
      val s = u.scheme?.lowercase()
      require((s == "https" || s == "http") && u.userInfo == null && args.url.length <= 2048) {
        "Only valid http(s) URLs without credentials are allowed"
      }
      hostActivity().startActivity(Intent(Intent.ACTION_VIEW, u).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
      invoke.resolve(JSObject().put("opened", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Could not open external URL") }
  }

  @Command fun openBrowser(invoke: Invoke) {
    try {
      val args = invoke.parseArgs(BrowserArgs::class.java)
      require(IsolatedBrowserActivity.allowed(args.url)) { "Public HTTPS only; Tor/local/private URLs are not supported" }
      val host = hostActivity()
      host.startActivity(Intent(host, IsolatedBrowserActivity::class.java).putExtra("url", args.url))
      invoke.resolve(JSObject().put("mode", "isolated-activity").put("walletBridge", false))
    } catch (e: Exception) { invoke.reject(e.message ?: "Browser could not open") }
  }

  @Command fun closeBrowser(invoke: Invoke) {
    hostActivity().runOnUiThread {
      IsolatedBrowserActivity.current?.get()?.finish()
      mainActivity()?.embedClose()
      invoke.resolve(JSObject().put("closed", true))
    }
  }

  @Command fun embedOpen(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedOpenArgs::class.java)
      val host = mainActivity() ?: return invoke.reject("MainActivity unavailable")
      host.embedOpen(a.url, a.x, a.y, a.w, a.h, a.bg, a.zoom, a.allowOnion, a.tabId) { res ->
        res.onSuccess { invoke.resolve(JSObject().put("opened", true)) }
          .onFailure { invoke.reject(it.message ?: "Embedded browser open failed") }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "Embedded browser open failed") }
  }

  @Command fun embedBounds(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedBoundsArgs::class.java)
      mainActivity()?.embedBounds(a.x, a.y, a.w, a.h, a.tabId)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Bounds update failed") }
  }

  @Command fun embedNavigate(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedNavArgs::class.java)
      val host = mainActivity() ?: return invoke.reject("MainActivity unavailable")
      host.embedNavigate(a.url, a.allowOnion, a.tabId) { res ->
        res.onSuccess { invoke.resolve(JSObject().put("ok", true)) }
          .onFailure { invoke.reject(it.message ?: "Navigate failed") }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "Navigate failed") }
  }

  @Command fun embedVisible(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedVisibleArgs::class.java)
      mainActivity()?.embedVisible(a.visible, a.tabId)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Visible update failed") }
  }

  @Command fun embedZoom(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedZoomArgs::class.java)
      mainActivity()?.embedZoom(a.zoom, a.tabId)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Zoom update failed") }
  }

  @Command fun embedHistory(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedHistoryArgs::class.java)
      val host = mainActivity()
      if (host == null) {
        invoke.resolve(JSObject().put("ok", true).put("navigated", false))
        return
      }
      host.embedHistory(a.action, a.tabId) { moved ->
        invoke.resolve(JSObject().put("ok", true).put("navigated", moved))
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "Browser history failed") }
  }

  @Command fun embedStop(invoke: Invoke) {
    val a = try { invoke.parseArgs(EmbedTabArg::class.java) } catch (_: Exception) { EmbedTabArg() }
    mainActivity()?.embedStop(a.tabId)
    invoke.resolve(JSObject().put("ok", true))
  }

  @Command fun embedFind(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedFindArgs::class.java)
      mainActivity()?.embedFind(a.query, a.backwards, a.tabId)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "Browser find failed") }
  }

  @Command fun embedClearData(invoke: Invoke) {
    mainActivity()?.embedClearData()
    invoke.resolve(JSObject().put("cleared", true))
  }

  @Command fun embedClose(invoke: Invoke) {
    val a = try { invoke.parseArgs(EmbedTabArg::class.java) } catch (_: Exception) { EmbedTabArg() }
    mainActivity()?.embedClose(a.tabId)
    invoke.resolve(JSObject().put("closed", true))
  }

  @Command fun xappOpen(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(XappOpenArgs::class.java)
      val host = mainActivity() ?: return invoke.reject("MainActivity unavailable")
      host.xappOpen(a.url, a.script, a.x, a.y, a.w, a.h, a.bg, a.zoom) { res ->
        res.onSuccess { invoke.resolve(JSObject().put("opened", true)) }
          .onFailure { invoke.reject(it.message ?: "X view open failed") }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "X view open failed") }
  }

  @Command fun xappBounds(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedBoundsArgs::class.java)
      mainActivity()?.xappBounds(a.x, a.y, a.w, a.h)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "X bounds update failed") }
  }

  @Command fun xappNavigate(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(XappNavArgs::class.java)
      val host = mainActivity() ?: return invoke.reject("MainActivity unavailable")
      host.xappNavigate(a.url) { res ->
        res.onSuccess { invoke.resolve(JSObject().put("ok", true)) }
          .onFailure { invoke.reject(it.message ?: "X navigate failed") }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "X navigate failed") }
  }

  @Command fun xappVisible(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedVisibleArgs::class.java)
      mainActivity()?.xappVisible(a.visible)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "X visibility update failed") }
  }

  @Command fun xappZoom(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(EmbedZoomArgs::class.java)
      mainActivity()?.xappZoom(a.zoom)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "X zoom update failed") }
  }

  @Command fun xappHistory(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(XappHistoryArgs::class.java)
      mainActivity()?.xappHistory(a.action)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "X history failed") }
  }

  @Command fun xappEval(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(XappEvalArgs::class.java)
      mainActivity()?.xappEval(a.js)
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) { invoke.reject(e.message ?: "X eval failed") }
  }

  @Command fun xappClose(invoke: Invoke) {
    mainActivity()?.xappClose()
    invoke.resolve(JSObject().put("closed", true))
  }

  // ── Pure AOSP Hardware Biometric Unlock (Zero Google / GMS — GrapheneOS & Pixel Titan M2) ──

  private fun deleteBioKey() {
    try {
      val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
      if (ks.containsAlias(BIO_KEYSTORE_ALIAS)) {
        ks.deleteEntry(BIO_KEYSTORE_ALIAS)
      }
    } catch (_: Exception) { }
  }

  private fun generateBioKey(strongBox: Boolean): SecretKey {
    val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
    val builder = KeyGenParameterSpec.Builder(
      BIO_KEYSTORE_ALIAS,
      KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
    )
      .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
      .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
      .setKeySize(256)
      .setUserAuthenticationRequired(true)
      .setInvalidatedByBiometricEnrollment(true)
    if (Build.VERSION.SDK_INT >= 30) {
      builder.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)
    } else {
      @Suppress("DEPRECATION")
      builder.setUserAuthenticationValidityDurationSeconds(-1)
    }
    if (strongBox && Build.VERSION.SDK_INT >= 28) {
      builder.setIsStrongBoxBacked(true)
    }
    gen.init(builder.build())
    return gen.generateKey()
  }

  private fun createHardwareBioKeyAndCipher(): Pair<SecretKey, Cipher> {
    deleteBioKey()
    if (Build.VERSION.SDK_INT >= 28) {
      try {
        val k = generateBioKey(strongBox = true)
        val c = Cipher.getInstance("AES/GCM/NoPadding").apply {
          init(Cipher.ENCRYPT_MODE, k)
        }
        return k to c
      } catch (e: Exception) {
        Log.w("RipleyBio", "StrongBox key/cipher unavailable, falling back to TEE Keystore: ${e.javaClass.simpleName}: ${e.message}")
        deleteBioKey()
      }
    }
    val k = generateBioKey(strongBox = false)
    val c = Cipher.getInstance("AES/GCM/NoPadding").apply {
      init(Cipher.ENCRYPT_MODE, k)
    }
    return k to c
  }

  private fun checkStrongBiometric(): Int {
    return if (Build.VERSION.SDK_INT >= 30) {
      val bm = activity.getSystemService(android.hardware.biometrics.BiometricManager::class.java)
      bm?.canAuthenticate(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_STRONG)
        ?: android.hardware.biometrics.BiometricManager.BIOMETRIC_ERROR_NO_HARDWARE
    } else if (Build.VERSION.SDK_INT == 29) {
      val bm = activity.getSystemService(android.hardware.biometrics.BiometricManager::class.java)
      @Suppress("DEPRECATION")
      bm?.canAuthenticate()
        ?: android.hardware.biometrics.BiometricManager.BIOMETRIC_ERROR_NO_HARDWARE
    } else {
      BiometricManager.from(activity)
        .canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG)
    }
  }

  @Command fun bioStatus(invoke: Invoke) {
    try {
      val res = checkStrongBiometric()
      val ok = res == BiometricManager.BIOMETRIC_SUCCESS
      invoke.resolve(
        JSObject()
          .put("supported", ok)
          .put("status", res)
      )
    } catch (e: Exception) {
      Log.w("RipleyBio", "bioStatus error: ${e.javaClass.simpleName}: ${e.message}")
      invoke.resolve(JSObject().put("supported", false).put("status", -1))
    }
  }

  @Command fun bioSeal(invoke: Invoke) {
    var plain: ByteArray? = null
    try {
      val a = invoke.parseArgs(BioSealArgs::class.java)
      val decoded = Base64.decode(a.secretBase64, Base64.DEFAULT)
      plain = decoded
      require(decoded.isNotEmpty() && decoded.size <= 4096) { "Invalid secret size" }
      val can = checkStrongBiometric()
      if (can != BiometricManager.BIOMETRIC_SUCCESS) {
        decoded.fill(0)
        plain = null
        invoke.resolve(JSObject().put("status", "unsupported").put("message", "No strong biometric enrolled (code $can)"))
        return
      }
      val (_, cipher) = createHardwareBioKeyAndCipher()
      // Ownership of `decoded` now transfers to the UI prompt callbacks; clear outer ref so outer catch won't race.
      plain = null
      val settled = AtomicBoolean(false)
      val finish = { obj: JSObject ->
        mainActivity()?.suppressNextAutoLock = false
        if (settled.compareAndSet(false, true)) invoke.resolve(obj)
      }
      val host = hostActivity()
      host.runOnUiThread {
        try {
          mainActivity()?.suppressNextAutoLock = true
          if (Build.VERSION.SDK_INT >= 28) {
            // Pure AOSP framework BiometricPrompt (API 28+): zero FragmentManager / ViewModel / R8 dependency.
            val exec = ContextCompat.getMainExecutor(host)
            val cancel = CancellationSignal()
            val builder = android.hardware.biometrics.BiometricPrompt.Builder(host)
              .setTitle(a.title.ifBlank { "Biometric unlock" })
              .apply { a.subtitle?.takeIf { it.isNotBlank() }?.let { setSubtitle(it) } }
              .setNegativeButton("Cancel", exec) { _, _ ->
                decoded.fill(0)
                finish(JSObject().put("status", "cancelled"))
              }
            if (Build.VERSION.SDK_INT >= 30) {
              builder.setAllowedAuthenticators(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_STRONG)
            }
            val prompt = builder.build()
            prompt.authenticate(
              android.hardware.biometrics.BiometricPrompt.CryptoObject(cipher),
              cancel,
              exec,
              object : android.hardware.biometrics.BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: android.hardware.biometrics.BiometricPrompt.AuthenticationResult) {
                  try {
                    val c = result.cryptoObject?.cipher ?: error("No crypto object")
                    val ct = c.doFinal(decoded)
                    val iv = c.iv
                    decoded.fill(0)
                    finish(
                      JSObject()
                        .put("status", "ok")
                        .put("ivBase64", Base64.encodeToString(iv, Base64.NO_WRAP))
                        .put("ctBase64", Base64.encodeToString(ct, Base64.NO_WRAP))
                    )
                  } catch (e: Exception) {
                    Log.w("RipleyBio", "bioSeal doFinal failed: ${e.javaClass.simpleName}: ${e.message}")
                    decoded.fill(0)
                    deleteBioKey()
                    finish(JSObject().put("status", "unsupported").put("message", e.message ?: "Seal failed"))
                  }
                }
                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                  Log.w("RipleyBio", "bioSeal auth error $errorCode: $errString")
                  decoded.fill(0)
                  val cancelled = errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_CANCELED ||
                    errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED ||
                    errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_LOCKOUT ||
                    errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_LOCKOUT_PERMANENT
                  if (!cancelled) deleteBioKey()
                  finish(
                    JSObject()
                      .put("status", if (cancelled) "cancelled" else "unsupported")
                      .put("errorCode", errorCode)
                      .put("message", errString.toString())
                  )
                }
              }
            )
          } else {
            decoded.fill(0)
            deleteBioKey()
            finish(JSObject().put("status", "unsupported").put("message", "Requires Android 9+"))
          }
        } catch (e: Exception) {
          Log.w("RipleyBio", "bioSeal prompt failed: ${e.javaClass.simpleName}: ${e.message}")
          decoded.fill(0)
          deleteBioKey()
          finish(JSObject().put("status", "unsupported").put("message", e.message ?: "Biometric prompt failed"))
        }
      }
    } catch (e: Exception) {
      plain?.fill(0)
      Log.w("RipleyBio", "bioSeal setup failed: ${e.javaClass.simpleName}: ${e.message}")
      deleteBioKey()
      invoke.resolve(JSObject().put("status", "unsupported").put("message", e.message ?: "Biometric setup failed"))
    }
  }

  @Command fun bioUnseal(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(BioUnsealArgs::class.java)
      val iv = Base64.decode(a.ivBase64, Base64.DEFAULT)
      val ct = Base64.decode(a.ctBase64, Base64.DEFAULT)
      if (iv.size != 12 || ct.size < 17 || ct.size > 4200) {
        invoke.resolve(JSObject().put("status", "gone").put("message", "Invalid biometric record"))
        return
      }
      val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
      val key = ks.getKey(BIO_KEYSTORE_ALIAS, null) as? SecretKey
      if (key == null) {
        invoke.resolve(JSObject().put("status", "gone").put("message", "Biometric key not found"))
        return
      }
      val cipher = try {
        Cipher.getInstance("AES/GCM/NoPadding").apply {
          init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, iv))
        }
      } catch (_: KeyPermanentlyInvalidatedException) {
        deleteBioKey()
        invoke.resolve(JSObject().put("status", "gone").put("message", "Biometrics changed on this device"))
        return
      } catch (e: Exception) {
        Log.w("RipleyBio", "bioUnseal cipher init failed: ${e.javaClass.simpleName}: ${e.message}")
        deleteBioKey()
        invoke.resolve(JSObject().put("status", "gone").put("message", e.message ?: "Biometric key unusable"))
        return
      }
      val settled = AtomicBoolean(false)
      val finish = { obj: JSObject ->
        activeBioCancel = null
        activeBioFinish = null
        mainActivity()?.suppressNextAutoLock = false
        if (settled.compareAndSet(false, true)) invoke.resolve(obj)
      }
      val host = hostActivity()
      fun startPrompt(attempt: Int) {
        if (settled.get()) return
        if (host.isFinishing || host.isDestroyed) {
          finish(JSObject().put("status", "cancelled"))
          return
        }
        val ma = mainActivity()
        if (ma != null && !ma.isScreenInteractive()) {
          finish(JSObject().put("status", "cancelled"))
          return
        }
        // Wait for Android Keyguard teardown + window focus so BiometricPrompt never collides
        // with GrapheneOS/AOSP fingerprint Keyguard dismissal and hangs bioBusy in Lock.tsx.
        val keyguardStillUp = ma?.isKeyguardLocked() == true && ma.lockScreenTakeover == false
        if (keyguardStillUp || !host.hasWindowFocus()) {
          if (attempt < 5) {
            host.window?.decorView?.postDelayed({ startPrompt(attempt + 1) }, 180)
              ?: finish(JSObject().put("status", "cancelled"))
          } else {
            finish(JSObject().put("status", "cancelled"))
          }
          return
        }
        try {
          ma?.suppressNextAutoLock = true
          if (Build.VERSION.SDK_INT >= 28) {
            // Pure AOSP framework BiometricPrompt (API 28+): zero FragmentManager / ViewModel / R8 dependency.
            val exec = ContextCompat.getMainExecutor(host)
            val cancel = CancellationSignal()
            activeBioCancel = cancel
            activeBioFinish = finish
            val builder = android.hardware.biometrics.BiometricPrompt.Builder(host)
              .setTitle(a.title.ifBlank { "Unlock" })
              .apply { a.subtitle?.takeIf { it.isNotBlank() }?.let { setSubtitle(it) } }
              .setNegativeButton("Use passcode", exec) { _, _ ->
                finish(JSObject().put("status", "cancelled"))
              }
            if (Build.VERSION.SDK_INT >= 30) {
              builder.setAllowedAuthenticators(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_STRONG)
            }
            val prompt = builder.build()
            prompt.authenticate(
              android.hardware.biometrics.BiometricPrompt.CryptoObject(cipher),
              cancel,
              exec,
              object : android.hardware.biometrics.BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: android.hardware.biometrics.BiometricPrompt.AuthenticationResult) {
                  try {
                    val c = result.cryptoObject?.cipher ?: error("No crypto object")
                    val plain = c.doFinal(ct)
                    val b64 = Base64.encodeToString(plain, Base64.NO_WRAP)
                    plain.fill(0)
                    finish(JSObject().put("status", "ok").put("secretBase64", b64))
                  } catch (e: Exception) {
                    Log.w("RipleyBio", "bioUnseal doFinal failed: ${e.javaClass.simpleName}: ${e.message}")
                    deleteBioKey()
                    finish(JSObject().put("status", "gone").put("message", e.message ?: "Decrypt failed"))
                  }
                }
                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                  Log.w("RipleyBio", "bioUnseal auth error $errorCode: $errString")
                  val isUserCancel = errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_CANCELED ||
                    errorCode == android.hardware.biometrics.BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED
                  val obj = JSObject().put("status", "cancelled").put("errorCode", errorCode)
                  if (!isUserCancel && errString.isNotBlank()) {
                    obj.put("message", errString.toString())
                  }
                  finish(obj)
                }
              }
            )
          } else {
            finish(JSObject().put("status", "gone").put("message", "Requires Android 9+"))
          }
        } catch (e: Exception) {
          Log.w("RipleyBio", "bioUnseal prompt failed: ${e.javaClass.simpleName}: ${e.message}")
          finish(JSObject().put("status", "cancelled").put("message", e.message ?: "Biometric prompt error"))
        }
      }
      host.runOnUiThread { startPrompt(0) }
    } catch (e: Exception) {
      Log.w("RipleyBio", "bioUnseal outer failed: ${e.javaClass.simpleName}: ${e.message}")
      invoke.resolve(JSObject().put("status", "gone").put("message", e.message ?: "Biometric error"))
    }
  }

  @Command fun bioClear(invoke: Invoke) {
    deleteBioKey()
    invoke.resolve(JSObject().put("cleared", true))
  }

  /** Emergency duress wipe of all Android hardware Keystore keys, NIP-55 grants & sealed secrets,
   *  overlay WebViews, cookies, clipboard, and share temp files. */
  @Command fun duressWipe(invoke: Invoke) {
    try {
      // 1. Wipe NIP-55 grants, sealed background keys, NIP-55 Keystore key, and legacy nip55_store prefs.
      Nip55Store.clearAll(activity)
      try {
        activity.getSharedPreferences("nip55_store", Context.MODE_PRIVATE).edit().clear().commit()
      } catch (_: Exception) { }

      // 2. Wipe biometric unlock Keystore key and Watch-Sync Keystore key + SharedPreferences.
      deleteBioKey()
      try {
        activity.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit().clear().commit()
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        if (ks.containsAlias(KEYSTORE_ALIAS)) {
          ks.deleteEntry(KEYSTORE_ALIAS)
        }
      } catch (_: Exception) { }

      // 3. Wipe transient share cache files.
      try {
        java.io.File(activity.cacheDir, "share").listFiles()?.forEach { f ->
          try { f.delete() } catch (_: Exception) { }
        }
      } catch (_: Exception) { }

      // 4. Close overlay WebViews, clear WebView cookies, and clear sensitive clipboard on UI thread.
      val host = hostActivity()
      host.runOnUiThread {
        try {
          IsolatedBrowserActivity.current?.get()?.finish()
          mainActivity()?.embedClose()
          mainActivity()?.xappClose()
          android.webkit.CookieManager.getInstance().let { cm ->
            cm.removeAllCookies(null)
            cm.flush()
          }
          val cb = activity.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
          if (Build.VERSION.SDK_INT >= 28) {
            cb?.clearPrimaryClip()
          } else {
            cb?.setPrimaryClip(ClipData.newPlainText("", ""))
          }
        } catch (_: Exception) { }
        invoke.resolve(JSObject().put("wiped", true))
      }
    } catch (e: Exception) {
      invoke.resolve(JSObject().put("wiped", false).put("error", e.message ?: "Android wipe error"))
    }
  }

  private fun resolveXmradarLaunch(): Pair<String, Intent>? {
    val pm = activity.packageManager
    for (pkg in XMRADAR_PACKAGES) {
      val launch = pm.getLaunchIntentForPackage(pkg)
      if (launch != null) return pkg to launch
    }
    return null
  }

  private fun isAllowedXUrl(raw: String): Boolean {
    val u = Uri.parse(raw)
    if (!u.scheme.equals("https", ignoreCase = true) || u.userInfo != null || raw.length > 2048) return false
    val h = (u.host ?: return false).trimEnd('.').lowercase()
    return h == "x.com" || h == "twitter.com" || h.endsWith(".x.com") || h.endsWith(".twitter.com")
  }

  /** Detect whether the standalone XMRadar Android app (`rip.kyc.xmradar` / `.debug`) is installed. */
  @Command fun xmradarAppStatus(invoke: Invoke) {
    try {
      val found = resolveXmradarLaunch()
      val out = JSObject().put("installed", found != null)
      if (found != null) out.put("packageName", found.first)
      invoke.resolve(out)
    } catch (e: Exception) {
      invoke.resolve(JSObject().put("installed", false))
    }
  }

  /** Launch the installed XMRadar Android app (preferring an explicit x.com deep link if supported,
   *  otherwise its standard launcher activity). */
  @Command fun openXmradarApp(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(OpenXmradarArgs::class.java)
      val found = resolveXmradarLaunch()
      if (found == null) {
        invoke.resolve(JSObject().put("opened", false).put("installed", false))
        return
      }
      val (pkg, launchIntent) = found
      val url = a.url?.trim()?.takeIf { it.isNotEmpty() && isAllowedXUrl(it) }
      val targetIntent = if (url != null) {
        val viewIntent = Intent(Intent.ACTION_VIEW, Uri.parse(url)).apply { setPackage(pkg) }
        if (activity.packageManager.resolveActivity(viewIntent, 0) != null) viewIntent else launchIntent
      } else {
        launchIntent
      }
      targetIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
      val host = hostActivity()
      host.runOnUiThread {
        try {
          host.startActivity(targetIntent)
          invoke.resolve(JSObject().put("opened", true).put("installed", true).put("packageName", pkg))
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Could not launch XMRadar")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not launch XMRadar")
    }
  }

  /** Native Android Share Sheet (outbound `ACTION_SEND` chooser for text, URLs, or cached files/images). */
  @Command fun share(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(ShareArgs::class.java)
      val title = a.title?.trim()?.take(200)
      val text = a.text?.trim()?.take(131072)
      val url = a.url?.trim()?.take(4096)
      val combinedText = listOfNotNull(
        text?.takeIf { it.isNotEmpty() },
        url?.takeIf { it.isNotEmpty() && (text == null || !text.contains(it)) }
      ).joinToString("\n")

      val hasFile = !a.fileBase64.isNullOrBlank()
      require(hasFile || combinedText.isNotEmpty()) { "Nothing to share" }

      val sendIntent = Intent(Intent.ACTION_SEND)
      if (hasFile) {
        val raw = Base64.decode(a.fileBase64!!, Base64.DEFAULT)
        require(raw.isNotEmpty() && raw.size <= 16 * 1024 * 1024) { "Shared file exceeds 16 MiB limit" }
        val safeName = (a.fileName?.trim() ?: "ripley-share.bin")
          .replace(Regex("[^a-zA-Z0-9._-]"), "_")
          .take(96)
          .ifBlank { "ripley-share.bin" }
        val shareDir = java.io.File(activity.cacheDir, "share").apply { mkdirs() }
        // Clean stale share cache files older than 1 hour.
        val cutoff = System.currentTimeMillis() - 3600_000L
        shareDir.listFiles()?.forEach { f ->
          if (f.isFile && f.lastModified() < cutoff) f.delete()
        }
        val outFile = java.io.File(shareDir, "${System.currentTimeMillis()}_$safeName")
        outFile.writeBytes(raw)
        val contentUri = FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", outFile)
        sendIntent.type = a.mime?.trim()?.takeIf { it.isNotEmpty() } ?: "application/octet-stream"
        sendIntent.putExtra(Intent.EXTRA_STREAM, contentUri)
        sendIntent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        if (combinedText.isNotEmpty()) sendIntent.putExtra(Intent.EXTRA_TEXT, combinedText)
      } else {
        sendIntent.type = "text/plain"
        sendIntent.putExtra(Intent.EXTRA_TEXT, combinedText)
      }
      if (!title.isNullOrEmpty()) {
        sendIntent.putExtra(Intent.EXTRA_SUBJECT, title)
        sendIntent.putExtra(Intent.EXTRA_TITLE, title)
      }

      val chooser = Intent.createChooser(sendIntent, title?.takeIf { it.isNotEmpty() } ?: "Share")
      val host = hostActivity()
      host.runOnUiThread {
        try {
          mainActivity()?.suppressNextAutoLock = true
          host.startActivity(chooser)
          invoke.resolve(JSObject().put("shared", true))
        } catch (e: Exception) {
          mainActivity()?.suppressNextAutoLock = false
          invoke.reject(e.message ?: "Could not open share sheet")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Share failed")
    }
  }

  @Command fun saveExport(invoke: Invoke) {
    if (!activityResultInFlight.compareAndSet(false, true)) {
      invoke.reject("Another system dialog is already open")
      return
    }
    try {
      val a = invoke.parseArgs(ExportArgs::class.java)
      require(a.name.length in 1..120 && !a.name.contains('/') && !a.name.contains('\\')) { "Invalid export name" }
      require(a.base64.length <= 24 * 1024 * 1024) { "Export exceeds size limit" }
      val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
        addCategory(Intent.CATEGORY_OPENABLE)
        type = a.mime
        putExtra(Intent.EXTRA_TITLE, a.name)
      }
      mainActivity()?.suppressNextAutoLock = true
      startActivityForResult(invoke, intent, "exportResult")
    } catch (e: Exception) {
      activityResultInFlight.set(false)
      mainActivity()?.suppressNextAutoLock = false
      invoke.reject(e.message ?: "Save picker failed")
    }
  }

  @ActivityCallback fun exportResult(invoke: Invoke, result: ActivityResult) {
    activityResultInFlight.set(false)
    if (result.resultCode != Activity.RESULT_OK) {
      invoke.resolve(JSObject().put("saved", false).put("cancelled", true))
      return
    }
    try {
      val a = invoke.parseArgs(ExportArgs::class.java)
      val uri = result.data?.data ?: error("No destination")
      ioExecutor.execute {
        try {
          val bytes = Base64.decode(a.base64, Base64.DEFAULT)
          require(bytes.size <= 16 * 1024 * 1024) { "Export exceeds size limit" }
          activity.contentResolver.openOutputStream(uri, "wt")?.use { it.write(bytes) }
            ?: error("Destination cannot be written")
          invoke.resolve(JSObject().put("saved", true).put("bytes", bytes.size).put("uri", uri.toString()))
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Export write failed")
        }
      }
    } catch (e: Exception) { invoke.reject(e.message ?: "Export write failed") }
  }

  private fun homeAliasComponent(): ComponentName =
    ComponentName(activity.packageName, "${activity.packageName}.HomeLauncher")

  private fun isHomeAliasEnabled(): Boolean {
    // Single source of truth: MainActivity.isHomeAliasEnabled() also treats the
    // manifest default (never toggled) as enabled, which is what the OS does.
    mainActivity()?.let { return it.isHomeAliasEnabled() }
    return try {
      when (activity.packageManager.getComponentEnabledSetting(homeAliasComponent())) {
        PackageManager.COMPONENT_ENABLED_STATE_ENABLED -> true
        PackageManager.COMPONENT_ENABLED_STATE_DEFAULT ->
          activity.packageManager.getActivityInfo(homeAliasComponent(), 0).enabled
        else -> false
      }
    } catch (_: Exception) {
      false
    }
  }

  private fun setHomeAliasState(enabled: Boolean) {
    val desired = if (enabled) {
      PackageManager.COMPONENT_ENABLED_STATE_ENABLED
    } else {
      PackageManager.COMPONENT_ENABLED_STATE_DISABLED
    }
    activity.packageManager.setComponentEnabledSetting(homeAliasComponent(), desired, PackageManager.DONT_KILL_APP)
  }

  private fun isHomeRoleSupported(): Boolean {
    return try {
      if (Build.VERSION.SDK_INT >= 29) {
        val rm = activity.getSystemService(RoleManager::class.java)
        if (rm != null && rm.isRoleAvailable(RoleManager.ROLE_HOME)) return true
      }
      resolveSystemIntent(Intent(Settings.ACTION_HOME_SETTINGS)) != null
    } catch (_: Exception) {
      false
    }
  }

  private fun homeStatusObject(): JSObject {
    val enabled = isHomeAliasEnabled()
    val ma = mainActivity()
    val isDefault = enabled && ma?.isDefaultHomeLauncher() == true
    return JSObject()
      .put("supported", isHomeRoleSupported())
      .put("enabled", enabled)
      .put("isDefault", isDefault)
      .put("takeoverLockScreen", ma?.lockScreenTakeover == true)
      .put("relyOnAndroidLock", ma?.relyOnAndroidLock != false)
      .put("keyguardSecure", ma?.isKeyguardSecure() == true)
  }

  @Command fun setLockScreenPrefs(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(LockScreenPrefsArgs::class.java)
      val ma = mainActivity()
      ma?.setLockScreenPrefs(a.takeover, a.relyOnAndroidLock)
      invoke.resolve(
        JSObject()
          .put("takeoverLockScreen", a.takeover)
          .put("relyOnAndroidLock", a.relyOnAndroidLock)
          .put("keyguardSecure", ma?.isKeyguardSecure() == true)
      )
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to update lock screen preferences")
    }
  }

  @Command fun dismissKeyguard(invoke: Invoke) {
    try {
      mainActivity()?.dismissKeyguardIfNeeded()
      invoke.resolve(JSObject().put("ok", true))
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to dismiss keyguard")
    }
  }

  @Command fun getHomeLauncherStatus(invoke: Invoke) {
    try {
      invoke.resolve(homeStatusObject())
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to read home launcher status")
    }
  }

  /** Enable or disable the optional .HomeLauncher alias (CATEGORY_HOME).
   *  - Enabling turns on .HomeLauncher and launches RoleManager (API 29+) with fallback to
   *    Settings.ACTION_HOME_SETTINGS; if the user cancels the role sheet, the alias stays off
   *    unless they had already enabled it.
   *  - Disabling while RipleyOS IS the active default Home launcher first opens Android's
   *    Default Home App settings so the user chooses another launcher before the alias is
   *    disabled (avoiding Android 14/15 killing the foreground home task or stranding ROLE_HOME). */
  @Command fun setHomeLauncherEnabled(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(HomeLauncherArgs::class.java)
      val currentlyDefault = mainActivity()?.isDefaultHomeLauncher() == true

      if (!a.enabled) {
        if (currentlyDefault) {
          val picker = resolveSystemIntent(Intent(Settings.ACTION_HOME_SETTINGS))
            ?: resolveSystemIntent(Intent(Settings.ACTION_SETTINGS))
          if (picker == null) {
            invoke.resolve(homeStatusObject())
            return
          }
          picker.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
          val host = hostActivity()
          host.runOnUiThread {
            try {
              mainActivity()?.suppressNextAutoLock = true
              mainActivity()?.pendingDisableHomeAlias = true
              host.startActivity(picker)
            } catch (_: Exception) {
              mainActivity()?.suppressNextAutoLock = false
              mainActivity()?.pendingDisableHomeAlias = false
            }
            invoke.resolve(homeStatusObject())
          }
          return
        }
        mainActivity()?.pendingDisableHomeAlias = false
        setHomeAliasState(false)
        invoke.resolve(JSObject().put("supported", isHomeRoleSupported()).put("enabled", false).put("isDefault", false))
        return
      }

      mainActivity()?.pendingDisableHomeAlias = false
      setHomeAliasState(true)

      if (a.promptDefault && !currentlyDefault) {
        val roleIntent = if (Build.VERSION.SDK_INT >= 29) {
          val rm = activity.getSystemService(RoleManager::class.java)
          if (rm != null && rm.isRoleAvailable(RoleManager.ROLE_HOME) && !rm.isRoleHeld(RoleManager.ROLE_HOME)) {
            rm.createRequestRoleIntent(RoleManager.ROLE_HOME)
          } else null
        } else null
        val fallbackIntent = resolveSystemIntent(Intent(Settings.ACTION_HOME_SETTINGS))
          ?: resolveSystemIntent(Intent(Settings.ACTION_SETTINGS))

        val host = hostActivity()
        host.runOnUiThread {
          var launched = false
          mainActivity()?.suppressNextAutoLock = true
          if (roleIntent != null) {
            try {
              // RequestRoleActivity validates getCallingPackage(), so launch via Activity.startActivityForResult
              // without tying a Tauri Invoke callback to it (HomeLauncher re-entry can preempt onActivityResult).
              @Suppress("DEPRECATION")
              host.startActivityForResult(roleIntent, 0x5248)
              launched = true
            } catch (_: Exception) { /* fall through to system Home Settings */ }
          }
          if (!launched && fallbackIntent != null) {
            try {
              fallbackIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
              host.startActivity(fallbackIntent)
              launched = true
            } catch (_: Exception) { /* ignore */ }
          }
          if (!launched) {
            mainActivity()?.suppressNextAutoLock = false
          }
          invoke.resolve(homeStatusObject())
        }
        return
      }

      invoke.resolve(homeStatusObject())
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to update home launcher setting")
    }
  }

  /** Resolve an implicit system settings intent strictly to a system-installed handler
   *  (FLAG_SYSTEM / FLAG_UPDATED_SYSTEM_APP) so a third-party app cannot hijack the escape hatch. */
  private fun resolveSystemIntent(intent: Intent): Intent? {
    val pm = activity.packageManager
    val matches = if (Build.VERSION.SDK_INT >= 33) {
      pm.queryIntentActivities(intent, PackageManager.ResolveInfoFlags.of(PackageManager.MATCH_DEFAULT_ONLY.toLong()))
    } else {
      @Suppress("DEPRECATION")
      pm.queryIntentActivities(intent, PackageManager.MATCH_DEFAULT_ONLY)
    }
    val sys = matches.firstOrNull { ri ->
      val flags = ri.activityInfo?.applicationInfo?.flags ?: 0
      (flags and (ApplicationInfo.FLAG_SYSTEM or ApplicationInfo.FLAG_UPDATED_SYSTEM_APP)) != 0
    } ?: return null
    return Intent(intent).setComponent(ComponentName(sys.activityInfo.packageName, sys.activityInfo.name))
  }

  /** Direct escape hatch into Android System / Wi-Fi / Default Home Settings so a user running
   *  RipleyOS as their default launcher can always manage network or switch launchers. */
  @Command fun openAndroidSettings(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(AndroidSettingsArgs::class.java)
      val action = when (a.target.trim().lowercase()) {
        "home" -> Settings.ACTION_HOME_SETTINGS
        "wifi" -> Settings.ACTION_WIFI_SETTINGS
        "network" -> Settings.ACTION_WIRELESS_SETTINGS
        "security" -> Settings.ACTION_SECURITY_SETTINGS
        else -> Settings.ACTION_SETTINGS
      }
      val resolved = resolveSystemIntent(Intent(action))
        ?: resolveSystemIntent(Intent(Settings.ACTION_SETTINGS))
        ?: error("Android Settings is unavailable")
      resolved.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
      val host = hostActivity()
      host.runOnUiThread {
        try {
          host.startActivity(resolved)
          invoke.resolve(JSObject().put("opened", true))
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Could not open Android settings")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not open Android settings")
    }
  }

  private fun drawableToDataUri(cacheKey: String, drawable: Drawable): String {
    appIconCache[cacheKey]?.let { return it }
    val size = 128
    val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
    val canvas = Canvas(bmp)
    drawable.setBounds(0, 0, size, size)
    drawable.draw(canvas)
    val out = ByteArrayOutputStream()
    val mime: String
    if (Build.VERSION.SDK_INT >= 30) {
      bmp.compress(Bitmap.CompressFormat.WEBP_LOSSY, 80, out)
      mime = "image/webp"
    } else {
      @Suppress("DEPRECATION")
      bmp.compress(Bitmap.CompressFormat.WEBP, 80, out)
      mime = "image/webp"
    }
    bmp.recycle()
    val uri = "data:$mime;base64," + Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP)
    if (appIconCache.size >= 240) {
      appIconCache.clear()
    }
    appIconCache[cacheKey] = uri
    return uri
  }

  private data class DeviceAppInfo(val pkg: String, val cls: String, val label: String, val icon: String)

  /** List launchable Android apps (ACTION_MAIN + CATEGORY_LAUNCHER) for the Device Apps drawer.
   *  Uses the manifest <queries> intent declaration (no QUERY_ALL_PACKAGES needed). */
  @Command fun listDeviceApps(invoke: Invoke) {
    ioExecutor.execute {
      try {
        val pm = activity.packageManager
        val mainIntent = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        val resolved = if (Build.VERSION.SDK_INT >= 33) {
          pm.queryIntentActivities(mainIntent, PackageManager.ResolveInfoFlags.of(0))
        } else {
          @Suppress("DEPRECATION")
          pm.queryIntentActivities(mainIntent, 0)
        }
        val selfPkg = activity.packageName
        val seen = HashSet<String>()
        val entries = ArrayList<DeviceAppInfo>(resolved.size)
        for (ri in resolved) {
          val ai = ri.activityInfo ?: continue
          val pkg = ai.packageName ?: continue
          val cls = ai.name ?: continue
          if (pkg == selfPkg) continue
          val key = "$pkg/$cls"
          if (!seen.add(key)) continue
          val label = try {
            ri.loadLabel(pm).toString().trim().takeIf { it.isNotEmpty() } ?: pkg
          } catch (_: Exception) { pkg }
          val icon = try {
            val ver = try {
              val pi = if (Build.VERSION.SDK_INT >= 33) {
                pm.getPackageInfo(pkg, PackageManager.PackageInfoFlags.of(0))
              } else {
                @Suppress("DEPRECATION")
                pm.getPackageInfo(pkg, 0)
              }
              if (Build.VERSION.SDK_INT >= 28) pi.longVersionCode else @Suppress("DEPRECATION") pi.versionCode.toLong()
            } catch (_: Exception) { 0L }
            drawableToDataUri("$key@$ver", ri.loadIcon(pm))
          } catch (_: Exception) { "" }
          entries.add(DeviceAppInfo(pkg, cls, label, icon))
        }
        entries.sortWith(compareBy<DeviceAppInfo> { it.label.lowercase() }.thenBy { it.pkg })
        val arr = org.json.JSONArray()
        for (e in entries) {
          arr.put(
            JSObject()
              .put("packageName", e.pkg)
              .put("activityName", e.cls)
              .put("label", e.label)
              .put("icon", e.icon)
          )
        }
        invoke.resolve(JSObject().put("apps", arr))
      } catch (e: Exception) {
        invoke.reject(e.message ?: "Failed to list device apps")
      }
    }
  }

  /** Launch an installed Android app, strictly restricted to resolved CATEGORY_LAUNCHER activities.
   *  When an explicit activityName is provided, requires an exact match (never falls back to another activity). */
  @Command fun launchDeviceApp(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(LaunchDeviceAppArgs::class.java)
      val pkg = a.packageName.trim()
      val reqCls = a.activityName?.trim()?.takeIf { it.isNotEmpty() }
      require(pkg.isNotEmpty() && pkg != activity.packageName) { "Invalid package name" }

      val pm = activity.packageManager
      val query = Intent(Intent.ACTION_MAIN)
        .addCategory(Intent.CATEGORY_LAUNCHER)
        .setPackage(pkg)
      val matches = if (Build.VERSION.SDK_INT >= 33) {
        pm.queryIntentActivities(query, PackageManager.ResolveInfoFlags.of(0))
      } else {
        @Suppress("DEPRECATION")
        pm.queryIntentActivities(query, 0)
      }
      val chosen = if (reqCls != null) {
        matches.firstOrNull { it.activityInfo?.name == reqCls }
          ?: error("Requested app activity is no longer available")
      } else {
        matches.firstOrNull() ?: error("App is not launchable")
      }

      val launch = Intent(Intent.ACTION_MAIN).apply {
        addCategory(Intent.CATEGORY_LAUNCHER)
        component = ComponentName(chosen.activityInfo.packageName, chosen.activityInfo.name)
        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED)
      }
      val host = hostActivity()
      host.runOnUiThread {
        try {
          val root = host.window?.decorView
          val opts = if (root != null && root.width > 0 && root.height > 0) {
            val w = (root.width / 6).coerceAtLeast(64)
            val h = (root.height / 6).coerceAtLeast(64)
            val startX = (root.width - w) / 2
            val startY = (root.height * 2 / 3 - h / 2).coerceIn(0, (root.height - h).coerceAtLeast(0))
            android.app.ActivityOptions.makeClipRevealAnimation(root, startX, startY, w, h).toBundle()
          } else null
          // Resolve first and give WebView 2 frames (~32 ms) to dismiss DeviceAppsSheet / Start
          // drawer cleanly before startActivity pauses it, so Android's Home surface snapshot
          // never captures an open drawer that flashes shut when swiping back Home.
          invoke.resolve(JSObject().put("launched", true))
          val launchNow = Runnable {
            try {
              if (!host.isFinishing && !host.isDestroyed) {
                host.startActivity(launch, opts)
              }
            } catch (_: Exception) { }
          }
          if (root != null) {
            root.postDelayed(launchNow, 32)
          } else {
            launchNow.run()
          }
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Could not launch app")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not launch app")
    }
  }

  /** Snapshot of the active third-party notifications the user can see in the system
   *  shade. Empty (not an error) when Notification access has not been granted yet. */
  @Command fun listDeviceNotifications(invoke: Invoke) {
    notifyExecutor.execute {
      try {
        val svc = RosNotificationListener.current()
        val arr = svc?.snapshotJson() ?: org.json.JSONArray()
        invoke.resolve(
          JSObject()
            .put("notifications", arr)
            .put("granted", RosNotificationListener.isAccessGranted(activity))
            .put("connected", svc != null && RosNotificationListener.isConnected())
        )
      } catch (e: Exception) {
        invoke.reject(e.message ?: "Failed to list Android notifications")
      }
    }
  }

  /** Dismiss one active notification (same effect as swiping it away in the system shade). */
  @Command fun cancelDeviceNotification(invoke: Invoke) {
    notifyExecutor.execute {
      try {
        val a = invoke.parseArgs(NotificationKeyArgs::class.java)
        val key = a.key.trim()
        require(key.isNotEmpty() && key.length <= 512) { "Invalid notification key" }
        val ok = RosNotificationListener.current()?.cancelByKey(key) ?: false
        invoke.resolve(JSObject().put("cancelled", ok))
      } catch (e: Exception) {
        invoke.reject(e.message ?: "Could not dismiss notification")
      }
    }
  }

  /** Whether the user granted Notification access and whether the listener is bound. */
  @Command fun notificationListenerStatus(invoke: Invoke) {
    try {
      invoke.resolve(
        JSObject()
          .put("granted", RosNotificationListener.isAccessGranted(activity))
          .put("connected", RosNotificationListener.current() != null && RosNotificationListener.isConnected())
      )
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Notification listener status unavailable")
    }
  }

  /** Open Settings → Notification access so the user can grant it from the UI. */
  @Command fun openNotificationListenerSettings(invoke: Invoke) {
    try {
      val host = hostActivity()
      host.runOnUiThread {
        try {
          RosNotificationListener.openAccessSettings(host)
          invoke.resolve(JSObject().put("opened", true))
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Could not open notification access settings")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not open notification access settings")
    }
  }

  // ── Background & Battery Unlimiting Bridge ──

  private fun canResolveActivity(intent: Intent): Boolean {
    return try {
      val pm = activity.packageManager
      val info = if (Build.VERSION.SDK_INT >= 33) {
        pm.resolveActivity(intent, PackageManager.ResolveInfoFlags.of(0))
      } else {
        @Suppress("DEPRECATION")
        pm.resolveActivity(intent, 0)
      }
      info != null
    } catch (_: Exception) {
      false
    }
  }

  private fun appDetailsIntent(pkg: String): Intent =
    Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$pkg"))

  private fun appNotificationsIntent(pkg: String): Intent =
    Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).apply {
      putExtra(Settings.EXTRA_APP_PACKAGE, pkg)
    }

  private fun launchFirstIntent(context: Context, intents: List<Intent>): Boolean {
    val needsNewTask = context !is Activity
    for (intent in intents) {
      try {
        if (needsNewTask) {
          intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        context.startActivity(intent)
        return true
      } catch (_: ActivityNotFoundException) {
        // try next fallback
      } catch (_: SecurityException) {
        // try next fallback
      } catch (_: Exception) {
        // try next fallback
      }
    }
    return false
  }

  @Command fun backgroundStatus(invoke: Invoke) {
    try {
      val ctx = hostActivity()
      val pkg = ctx.packageName
      val batteryUnrestricted = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
        try {
          val pm = ctx.getSystemService(Context.POWER_SERVICE) as? PowerManager
          pm?.isIgnoringBatteryOptimizations(pkg) ?: false
        } catch (_: Exception) {
          false
        }
      } else {
        true
      }
      val notificationsEnabled = try {
        NotificationManagerCompat.from(ctx).areNotificationsEnabled()
      } catch (_: Exception) {
        false
      }
      val sdkInt = Build.VERSION.SDK_INT
      val manufacturer = (Build.MANUFACTURER ?: "").trim().lowercase(Locale.US)
      val rawBrand = (Build.BRAND ?: "").trim()
      val rawModel = (Build.MODEL ?: "").trim()
      val brandLower = rawBrand.lowercase(Locale.US)
      val deviceLabel = when {
        rawBrand.isEmpty() -> rawModel
        rawModel.isEmpty() -> rawBrand
        rawModel.lowercase(Locale.US).startsWith(brandLower) -> rawModel
        else -> "$rawBrand $rawModel"
      }
      val hasAggressiveOemKiller = AGGRESSIVE_OEM_BRANDS.any {
        manufacturer.contains(it) || brandLower.contains(it)
      }
      val canRequestBatteryExemption = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
        val directIntent = Intent(
          Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
          Uri.parse("package:$pkg")
        )
        canResolveActivity(directIntent) ||
          canResolveActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
      } else {
        false
      }
      invoke.resolve(
        JSObject()
          .put("batteryUnrestricted", batteryUnrestricted)
          .put("notificationsEnabled", notificationsEnabled)
          .put("sdkInt", sdkInt)
          .put("manufacturer", manufacturer)
          .put("deviceLabel", deviceLabel)
          .put("hasAggressiveOemKiller", hasAggressiveOemKiller)
          .put("canRequestBatteryExemption", canRequestBatteryExemption)
      )
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to read background status")
    }
  }

  @SuppressLint("BatteryLife")
  @Command fun requestBatteryUnrestricted(invoke: Invoke) {
    try {
      val host = hostActivity()
      val pkg = host.packageName
      val candidates = ArrayList<Intent>(3)
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
        candidates.add(
          Intent(
            Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
            Uri.parse("package:$pkg")
          )
        )
        candidates.add(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
      }
      candidates.add(appDetailsIntent(pkg))
      host.runOnUiThread {
        mainActivity()?.suppressNextAutoLock = true
        val launched = launchFirstIntent(host, candidates)
        if (!launched) {
          mainActivity()?.suppressNextAutoLock = false
        }
        invoke.resolve(JSObject().put("launched", launched))
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not request battery exemption")
    }
  }

  @Command fun requestNotifications(invoke: Invoke) {
    try {
      val host = hostActivity()
      val pkg = host.packageName
      val alreadyEnabled = try {
        NotificationManagerCompat.from(host).areNotificationsEnabled()
      } catch (_: Exception) {
        false
      }
      if (alreadyEnabled) {
        invoke.resolve(JSObject().put("enabled", true).put("launchedSettings", false))
        return
      }
      host.runOnUiThread {
        try {
          if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val granted = ActivityCompat.checkSelfPermission(
              host,
              Manifest.permission.POST_NOTIFICATIONS
            ) == PackageManager.PERMISSION_GRANTED
            if (!granted) {
              val prefs = host.getSharedPreferences(BG_PREFS_NAME, Context.MODE_PRIVATE)
              val alreadyAsked = prefs.getBoolean(PREF_NOTIF_ASKED, false)
              val showRationale = ActivityCompat.shouldShowRequestPermissionRationale(
                host,
                Manifest.permission.POST_NOTIFICATIONS
              )
              val permanentlyDenied = alreadyAsked && !showRationale
              if (!permanentlyDenied) {
                prefs.edit().putBoolean(PREF_NOTIF_ASKED, true).apply()
                mainActivity()?.suppressNextAutoLock = true
                ActivityCompat.requestPermissions(
                  host,
                  arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                  REQ_POST_NOTIFICATIONS
                )
                invoke.resolve(JSObject().put("enabled", false).put("launchedSettings", false))
                return@runOnUiThread
              }
            }
          }
          mainActivity()?.suppressNextAutoLock = true
          val launched = launchFirstIntent(
            host,
            listOf(appNotificationsIntent(pkg), appDetailsIntent(pkg))
          )
          if (!launched) {
            mainActivity()?.suppressNextAutoLock = false
          }
          invoke.resolve(JSObject().put("enabled", false).put("launchedSettings", launched))
        } catch (e: Exception) {
          mainActivity()?.suppressNextAutoLock = false
          invoke.reject(e.message ?: "Could not request notification permission")
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not request notification permission")
    }
  }

  @Command fun openAppSettings(invoke: Invoke) {
    try {
      val rawTarget = try {
        invoke.parseArgs(AppSettingsArgs::class.java).target
      } catch (_: Exception) {
        null
      }
      val target = rawTarget?.trim()?.lowercase(Locale.US)
      val host = hostActivity()
      val pkg = host.packageName
      val candidates = when (target) {
        "notifications" -> listOf(appNotificationsIntent(pkg), appDetailsIntent(pkg))
        "battery" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
          listOf(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS), appDetailsIntent(pkg))
        } else {
          listOf(appDetailsIntent(pkg))
        }
        else -> listOf(appDetailsIntent(pkg))
      }
      host.runOnUiThread {
        mainActivity()?.suppressNextAutoLock = true
        val launched = launchFirstIntent(host, candidates)
        if (!launched) {
          mainActivity()?.suppressNextAutoLock = false
        }
        invoke.resolve(JSObject().put("launched", launched))
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Could not open app settings")
    }
  }

  private val wallpaperExecutor = Executors.newSingleThreadExecutor()

  private fun parseWallpaperBaseColor(raw: String?): Int {
    val t = raw?.trim().orEmpty()
    if (t.isEmpty()) return Color.rgb(8, 11, 20)
    return try {
      Color.parseColor(t)
    } catch (_: Exception) {
      Color.rgb(8, 11, 20)
    }
  }

  @Command fun setSystemWallpaper(invoke: Invoke) {
    try {
      val a = invoke.parseArgs(SystemWallpaperArgs::class.java)
      val file = java.io.File(a.filePath)
      val appCtx = activity.applicationContext
      val dm = activity.resources.displayMetrics
      val screenW = dm.widthPixels.coerceIn(720, 3840)
      val screenH = dm.heightPixels.coerceIn(720, 3840)
      val fitMode = a.fit.trim().lowercase(Locale.US)
      val bgColor = parseWallpaperBaseColor(a.baseColor)
      val targetMode = a.target.trim().lowercase(Locale.US)
      val cleanup = a.deleteAfter

      wallpaperExecutor.execute {
        var srcBmp: Bitmap? = null
        var outBmp: Bitmap? = null
        try {
          if (!file.isFile) {
            invoke.resolve(JSObject().put("ok", false).put("reason", "missing_file"))
            return@execute
          }
          val wm = WallpaperManager.getInstance(appCtx)
          if (!wm.isWallpaperSupported || !wm.isSetWallpaperAllowed) {
            invoke.resolve(JSObject().put("ok", false).put("reason", "not_allowed"))
            return@execute
          }

          val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
          BitmapFactory.decodeFile(file.absolutePath, bounds)
          if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
            invoke.resolve(JSObject().put("ok", false).put("reason", "decode_bounds_failed"))
            return@execute
          }
          val maxTarget = maxOf(screenW, screenH) * 2
          var sample = 1
          while (bounds.outWidth / (sample * 2) >= maxTarget || bounds.outHeight / (sample * 2) >= maxTarget) {
            sample *= 2
          }
          val decodeOpts = BitmapFactory.Options().apply {
            inSampleSize = sample
            inPreferredConfig = Bitmap.Config.ARGB_8888
          }
          srcBmp = BitmapFactory.decodeFile(file.absolutePath, decodeOpts)
          val decoded = srcBmp
          if (decoded == null || decoded.width <= 0 || decoded.height <= 0) {
            invoke.resolve(JSObject().put("ok", false).put("reason", "decode_failed"))
            return@execute
          }

          outBmp = Bitmap.createBitmap(screenW, screenH, Bitmap.Config.ARGB_8888)
          val canvas = Canvas(outBmp)
          canvas.drawColor(bgColor)
          val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG or Paint.DITHER_FLAG)
          val sw = decoded.width.toFloat()
          val sh = decoded.height.toFloat()
          val dw = screenW.toFloat()
          val dh = screenH.toFloat()

          when (fitMode) {
            "contain" -> {
              val scale = minOf(dw / sw, dh / sh)
              val rw = sw * scale
              val rh = sh * scale
              val left = (dw - rw) * 0.5f
              val top = (dh - rh) * 0.5f
              canvas.drawBitmap(decoded, null, RectF(left, top, left + rw, top + rh), paint)
            }
            "center" -> {
              val left = (dw - sw) * 0.5f
              val top = (dh - sh) * 0.5f
              canvas.drawBitmap(decoded, null, RectF(left, top, left + sw, top + sh), paint)
            }
            "tile" -> {
              val stepX = decoded.width.coerceAtLeast(16)
              val stepY = decoded.height.coerceAtLeast(16)
              var y = 0
              while (y < screenH) {
                var x = 0
                while (x < screenW) {
                  canvas.drawBitmap(decoded, x.toFloat(), y.toFloat(), paint)
                  x += stepX
                }
                y += stepY
              }
            }
            else -> {
              val scale = maxOf(dw / sw, dh / sh)
              val rw = sw * scale
              val rh = sh * scale
              val left = (dw - rw) * 0.5f
              val top = (dh - rh) * 0.5f
              canvas.drawBitmap(decoded, null, RectF(left, top, left + rw, top + rh), paint)
            }
          }

          val which = when (targetMode) {
            "system" -> WallpaperManager.FLAG_SYSTEM
            "both" -> WallpaperManager.FLAG_LOCK or WallpaperManager.FLAG_SYSTEM
            else -> WallpaperManager.FLAG_LOCK
          }
          wm.setBitmap(outBmp, null, true, which)
          invoke.resolve(JSObject().put("ok", true).put("target", targetMode))
        } catch (e: Exception) {
          invoke.reject(e.message ?: "Failed to set Android wallpaper")
        } finally {
          try { srcBmp?.recycle() } catch (_: Exception) { }
          try { outBmp?.recycle() } catch (_: Exception) { }
          if (cleanup) {
            try { file.delete() } catch (_: Exception) { }
          }
        }
      }
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Failed to set Android wallpaper")
    }
  }
}
