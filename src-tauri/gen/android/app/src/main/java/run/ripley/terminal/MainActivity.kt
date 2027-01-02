package run.ripley.terminal

import android.Manifest
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.app.role.RoleManager
import android.os.PowerManager
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Color
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import android.os.BatteryManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.provider.OpenableColumns
import android.telephony.SignalStrength
import android.telephony.TelephonyCallback
import android.telephony.TelephonyManager
import android.util.Base64
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.webkit.ConsoleMessage
import android.webkit.CookieManager
import android.webkit.JavascriptInterface
import android.webkit.JsPromptResult
import android.webkit.JsResult
import android.webkit.PermissionRequest
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.net.InetAddress
import java.util.concurrent.Executors
import org.json.JSONObject
import android.widget.FrameLayout
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebSettingsCompat
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature

class MainActivity : TauriActivity() {
  companion object {
    const val EXTRA_HOME_LAUNCH = "run.ripley.terminal.HOME_LAUNCH"
    /** Long-lived policy for Vite's content-hashed /assets files (see installClientCachePolicy). */
    const val IMMUTABLE_ASSET_CACHE = "public, max-age=31536000, immutable"
    private const val UI_BARS_PREFS = "ripley_ui_bars_v1"
    private const val PREF_IMMERSIVE_BAR = "immersive_status_bar"
    private const val PREF_LIGHT_BARS = "light_system_bars"
    private const val PREF_LOCK_TAKEOVER = "lock_screen_takeover"
    private const val PREF_RELY_ANDROID_LOCK = "rely_on_android_lock"
    @Volatile private var currentRef: java.lang.ref.WeakReference<MainActivity>? = null
    @Volatile private var webViewCreatedProcessWide: Boolean = false

    /** Live MainActivity instance. Tauri's PluginManager keeps NativeIoPlugin alive across
     *  Activity recreations (configuration/cutout/relaunch), so plugin commands must resolve
     *  the current live Activity instead of the stale constructor reference. */
    fun currentInstance(): MainActivity? =
      currentRef?.get()?.takeIf { !it.isDestroyed && !it.isFinishing }

    init {
      // Load the Rust JNI library before onCreate calls nativeSetLaunchSoloApp/nativeDeepLink
      // (WryActivity only triggers Rust's static init inside super.onCreate).
      System.loadLibrary("ripley_terminal_lib")
    }
  }

  private external fun nativeLock()
  private external fun nativeBackgroundLock()
  private external fun nativeResume()
  private external fun nativeSetDormant(dormant: Boolean)
  private external fun nativeNetworkChanged()
  private external fun nativeSetLaunchSoloApp(appPath: String)
  private external fun nativeDeepLink(uri: String)
  private external fun nativeShareInbox(payloadJson: String)
  private external fun nativeBrowserEvent(source: String, message: String)
  private external fun nativeXappBridge(id: Long, request: String)

  @Volatile var suppressNextAutoLock: Boolean = false
  @Volatile var pendingDisableHomeAlias: Boolean = false
  private val shareIoExecutor = Executors.newSingleThreadExecutor()
  private var web: WebView? = null
  private val embedTabs = LinkedHashMap<String, WebView>()
  private var activeEmbedTabKey: String = "default"
  private val embedWeb: WebView?
    get() = embedTabs[activeEmbedTabKey]
  private var xappWeb: WebView? = null
  private var insetTop = 0
  private var insetBottom = 0
  private var insetLeft = 0
  private var insetRight = 0
  private var immersiveStatusBar = true
  private var lightSystemBars = false
  @Volatile var lockScreenTakeover = false
  @Volatile var relyOnAndroidLock = true
  private var cutoutTop = 0
  private var cutoutCenterWidth = 0
  private var cutoutLeftPad = 0
  private var cutoutRightPad = 0
  private var devBatteryLevel = -1
  private var devBatteryCharging = false
  private var devNetworkType = "none"
  private var devWifiLevel = -1
  private var devCellLevel = -1
  private var devVpnActive = false
  private val handler = Handler(Looper.getMainLooper())
  private var networkCallback: ConnectivityManager.NetworkCallback? = null
  private var batteryReceiver: BroadcastReceiver? = null
  private var unlockReceiver: BroadcastReceiver? = null
  private var telephonyCallback: Any? = null
  private var backInvokedCb: OnBackInvokedCallback? = null
  private var hasSeenNetwork = false
  @Volatile private var isForeground = false
  private var webPaused = false
  private var pendingNetworkRefresh = false
  private var lastPushedDeviceStatus: String? = null
  private var lastPushedInsetsKey: String? = null
  private var firstPageFinished = false
  private var foregroundMonitorsRegistered = false
  private var pendingProcessHandoff = false
  private val reapplyImmersiveRunnable = Runnable {
    if (immersiveStatusBar) {
      applyImmersiveStatusBar()
      pushInsets()
    }
  }
  private var pendingCameraRequest: PermissionRequest? = null
  private var pendingEmbedFileChooser: ValueCallback<Array<Uri>>? = null
  private var bootPumpTicks = 0
  private var bootPumpStarted = false
  private var clientCachePolicyInstalled = false
  private val navBarModeResId: Int by lazy {
    resources.getIdentifier("config_navBarInteractionMode", "integer", "android")
  }

  private val cameraPermissionLauncher = registerForActivityResult(
    ActivityResultContracts.RequestPermission()
  ) { granted ->
    val req = pendingCameraRequest
    pendingCameraRequest = null
    if (req != null) {
      if (granted) req.grant(arrayOf(PermissionRequest.RESOURCE_VIDEO_CAPTURE)) else req.deny()
    }
  }

  private val embedFileChooserLauncher = registerForActivityResult(
    ActivityResultContracts.StartActivityForResult()
  ) { res ->
    val cb = pendingEmbedFileChooser
    pendingEmbedFileChooser = null
    if (cb != null) {
      val uris = WebChromeClient.FileChooserParams.parseResult(res.resultCode, res.data)
      cb.onReceiveValue(uris)
    }
  }

  /** Re-push safe-area CSS tokens and gesture-nav flag while the ROS bundle boots (bounded, never infinite). */
  private val pump = object : Runnable {
    override fun run() {
      pushInsets(force = bootPumpTicks == 0)
      pushDeviceStatus()
      if (++bootPumpTicks < 12) {
        handler.postDelayed(this, 700)
      }
    }
  }

  /**
   * Start the bounded boot pump once, and only after the page has loaded (onPageFinished or a
   * 4 s fallback). Starting it from onCreate made it call evaluateJavascript every 700 ms during
   * the exact window in which the WebView parses/executes the ~10 MB first-screen bundle.
   */
  private fun startBootPump() {
    if (bootPumpStarted) return
    bootPumpStarted = true
    bootPumpTicks = 0
    handler.post(pump)
  }

  fun setSecureScreen(enabled: Boolean) {
    runOnUiThread {
      if (enabled) {
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
      } else {
        window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
      }
      if (Build.VERSION.SDK_INT >= 33) {
        setRecentsScreenshotEnabled(!enabled)
      }
    }
  }

  private fun themeSurfaceColor(): Int =
    if (lightSystemBars) Color.parseColor("#F4F3EF") else Color.parseColor("#08080B")

  private fun syncSurfaceBackground() {
    val bg = themeSurfaceColor()
    web?.setBackgroundColor(bg)
    if (firstPageFinished) {
      window.setBackgroundDrawable(android.graphics.drawable.ColorDrawable(bg))
    }
  }

  private fun applySystemBars() {
    WindowCompat.getInsetsController(window, window.decorView).apply {
      isAppearanceLightStatusBars = lightSystemBars
      isAppearanceLightNavigationBars = lightSystemBars
    }
    syncSurfaceBackground()
  }

  fun setSystemBars(light: Boolean) {
    runOnUiThread {
      lightSystemBars = light
      try {
        getSharedPreferences(UI_BARS_PREFS, Context.MODE_PRIVATE)
          .edit()
          .putBoolean(PREF_LIGHT_BARS, light)
          .apply()
      } catch (_: Exception) { }
      applySystemBars()
    }
  }

  /** Hide or show Android's system status bar so RipleyOS can render its own single unified status header. */
  fun setImmersiveStatusBar(enabled: Boolean) {
    runOnUiThread {
      immersiveStatusBar = enabled
      try {
        getSharedPreferences(UI_BARS_PREFS, Context.MODE_PRIVATE)
          .edit()
          .putBoolean(PREF_IMMERSIVE_BAR, enabled)
          .apply()
      } catch (_: Exception) { }
      handler.removeCallbacks(reapplyImmersiveRunnable)
      applyImmersiveStatusBar()
      findViewById<View>(android.R.id.content)?.let { ViewCompat.requestApplyInsets(it) }
      pushInsets()
      pushDeviceStatus()
    }
  }

  private fun scheduleImmersiveReapply() {
    if (!immersiveStatusBar) return
    handler.removeCallbacks(reapplyImmersiveRunnable)
    applyImmersiveStatusBar()
    pushInsets()
    // Android 14-16 SystemUI often finishes keyguard dismissal 150-500ms after onResume/onUserPresent
    // and briefly restores the status bar; re-hide cleanly once keyguard animation settles.
    handler.postDelayed(reapplyImmersiveRunnable, 260)
    handler.postDelayed(reapplyImmersiveRunnable, 680)
  }

  private fun applyImmersiveStatusBar() {
    val controller = WindowCompat.getInsetsController(window, window.decorView)
    controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
    if (immersiveStatusBar) {
      controller.hide(WindowInsetsCompat.Type.statusBars())
    } else {
      controller.show(WindowInsetsCompat.Type.statusBars())
    }
  }

  fun deviceStatusJson(): JSONObject {
    return JSONObject().apply {
      put("batteryLevel", devBatteryLevel)
      put("batteryCharging", devBatteryCharging)
      put("networkType", devNetworkType)
      put("wifiLevel", devWifiLevel)
      put("cellLevel", devCellLevel)
      put("vpnActive", devVpnActive)
      put("immersive", immersiveStatusBar)
    }
  }

  private fun pushDeviceStatus(force: Boolean = false) {
    if (!isForeground && !force) return
    val w = web ?: return
    val payload = deviceStatusJson().toString()
    if (!force && payload == lastPushedDeviceStatus) return
    lastPushedDeviceStatus = payload
    val js = "(function(){try{var d=$payload;window.__rosDeviceStatus=d;window.dispatchEvent(new CustomEvent('ros:device-status',{detail:d}));}catch(e){}})()"
    runOnUiThread { w.evaluateJavascript(js, null) }
  }

  private fun rssiToLevel(dbm: Int): Int {
    if (dbm == Int.MIN_VALUE || dbm >= 0) return -1
    return when {
      dbm >= -55 -> 4
      dbm >= -67 -> 3
      dbm >= -75 -> 2
      dbm >= -85 -> 1
      else -> 0
    }
  }

  private fun updateNetworkFromCaps(caps: NetworkCapabilities?) {
    if (caps == null) {
      devNetworkType = "none"
      devWifiLevel = -1
      devVpnActive = false
      return
    }
    devVpnActive = caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
    devNetworkType = when {
      caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
      caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
      caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
      caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) -> "wifi"
      else -> "none"
    }
    devWifiLevel = if (devNetworkType == "wifi" && Build.VERSION.SDK_INT >= 29) {
      rssiToLevel(caps.signalStrength)
    } else {
      -1
    }
  }

  private fun pauseMainWebView() {
    if (webPaused) return
    val w = web ?: return
    try {
      w.onPause()
      webPaused = true
    } catch (_: Exception) { }
  }

  private fun resumeMainWebView() {
    val w = web ?: return
    try {
      // Always call onResume/resumeTimers unconditionally: WryActivity.onPause() pauses
      // mWebView without setting `webPaused`, so gating on `webPaused` could leave
      // Chromium WebView suspended with blank/evicted app tiles right after Keyguard unlock.
      w.onResume()
      w.resumeTimers()
      webPaused = false
      w.invalidate()
      w.postInvalidateOnAnimation()
    } catch (_: Exception) { }
  }

  fun isKeyguardSecure(): Boolean {
    return try {
      (getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager)?.isKeyguardSecure == true
    } catch (_: Exception) {
      false
    }
  }

  fun isKeyguardLocked(): Boolean {
    return try {
      (getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager)?.isKeyguardLocked == true
    } catch (_: Exception) {
      false
    }
  }

  fun isScreenInteractive(): Boolean {
    return try {
      (getSystemService(Context.POWER_SERVICE) as? PowerManager)?.isInteractive ?: true
    } catch (_: Exception) {
      true
    }
  }

  private fun applyLockScreenTakeover() {
    val active = lockScreenTakeover && isDefaultHomeLauncher()
    if (Build.VERSION.SDK_INT >= 27) {
      setShowWhenLocked(active)
    } else {
      @Suppress("DEPRECATION")
      if (active) {
        window.addFlags(WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED)
      } else {
        window.clearFlags(WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED)
      }
    }
  }

  fun setLockScreenPrefs(takeover: Boolean, rely: Boolean) {
    runOnUiThread {
      lockScreenTakeover = takeover
      relyOnAndroidLock = rely
      try {
        getSharedPreferences(UI_BARS_PREFS, Context.MODE_PRIVATE)
          .edit()
          .putBoolean(PREF_LOCK_TAKEOVER, takeover)
          .putBoolean(PREF_RELY_ANDROID_LOCK, rely)
          .apply()
      } catch (_: Exception) { }
      applyLockScreenTakeover()
    }
  }

  fun dismissKeyguardIfNeeded() {
    runOnUiThread {
      if (Build.VERSION.SDK_INT >= 26) {
        val km = getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager ?: return@runOnUiThread
        if (km.isKeyguardLocked) {
          try {
            km.requestDismissKeyguard(this, null)
          } catch (_: Exception) { }
        }
      }
    }
  }

  private fun wakeInteractiveSurface(userPresent: Boolean) {
    if (isDestroyed || isFinishing) return
    isForeground = true
    currentRef = java.lang.ref.WeakReference(this)
    registerForegroundMonitors()
    applySystemBars()
    if (immersiveStatusBar) {
      scheduleImmersiveReapply()
    }
    resumeMainWebView()
    embedTabs.values.forEach { it.onResume() }
    xappWeb?.onResume()
    // Re-invalidate once after Android's Keyguard dismiss transition finishes so
    // Chromium re-composites all live WebView tiles instead of leaving fixed app layers blank.
    handler.postDelayed({
      if (isForeground && !isDestroyed && !isFinishing) {
        resumeMainWebView()
      }
    }, 120)
    nativeSetDormant(false)
    if (pendingNetworkRefresh) {
      pendingNetworkRefresh = false
      nativeNetworkChanged()
    }
    pushDeviceStatus(force = true)
    if (userPresent) {
      web?.evaluateJavascript(
        "(function(){try{window.__rosScreenOffAt=0;window.dispatchEvent(new CustomEvent('ros:android-user-present'));}catch(e){}})()",
        null
      )
    } else {
      web?.evaluateJavascript(
        "(function(){try{window.__rosScreenOffAt=0;window.dispatchEvent(new CustomEvent('ros:android-screen-on'));}catch(e){}})()",
        null
      )
    }
  }

  /** Quiesce launcher rendering, radio/battery broadcasts, and Arti Tor circuits while screen is off or backgrounded. */
  private fun enterLowPowerIdle() {
    isForeground = false
    handler.removeCallbacks(pump)
    handler.removeCallbacks(reapplyImmersiveRunnable)
    unregisterForegroundMonitors()
    embedTabs.values.forEach { it.onPause() }
    xappWeb?.onPause()
    pauseMainWebView()
    nativeSetDormant(true)
  }

  private fun registerScreenStateReceiver() {
    if (unlockReceiver != null) return
    try {
      val urx = object : BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
          when (intent?.action) {
            Intent.ACTION_SCREEN_OFF -> {
              runOnUiThread {
                // Guard against late-delivered SCREEN_OFF after the screen is already awake,
                // which otherwise leaves Chromium WebView frozen in onPause() after unlock.
                if (isScreenInteractive()) return@runOnUiThread
                if (lockScreenTakeover && isDefaultHomeLauncher()) {
                  // Lock ROS immediately while WebView is still awake so the Lock screen is
                  // already painted before pausing Chromium for screen-off battery savings.
                  // Stamp __rosScreenOffAt so Lock.tsx stays armed for wake instead of firing
                  // BiometricPrompt into a turning-off screen.
                  web?.evaluateJavascript(
                    "(function(){try{window.__rosScreenOffAt=Date.now();window.dispatchEvent(new CustomEvent('ros:android-screen-off'));}catch(e){}})()",
                    null
                  )
                  handler.postDelayed({
                    if (!isScreenInteractive()) enterLowPowerIdle()
                  }, 100)
                } else {
                  web?.evaluateJavascript(
                    "(function(){try{window.__rosScreenOffAt=Date.now();window.dispatchEvent(new CustomEvent('ros:android-screen-off'));}catch(e){}})()",
                    null
                  )
                  enterLowPowerIdle()
                }
              }
            }
            Intent.ACTION_SCREEN_ON -> {
              runOnUiThread {
                if (lockScreenTakeover && isDefaultHomeLauncher()) {
                  wakeInteractiveSurface(userPresent = false)
                } else if (immersiveStatusBar) {
                  scheduleImmersiveReapply()
                }
              }
            }
            Intent.ACTION_USER_PRESENT -> {
              runOnUiThread {
                // Always wake WebView + clear dormant on Keyguard unlock so a Home activity
                // resumed behind Keyguard never gets stuck with a paused WebView or dormant Tor.
                wakeInteractiveSurface(userPresent = true)
              }
            }
          }
        }
      }
      unlockReceiver = urx
      val filter = IntentFilter().apply {
        addAction(Intent.ACTION_USER_PRESENT)
        addAction(Intent.ACTION_SCREEN_ON)
        addAction(Intent.ACTION_SCREEN_OFF)
      }
      if (Build.VERSION.SDK_INT >= 33) {
        // Protected system broadcasts (SCREEN_OFF/SCREEN_ON/USER_PRESENT) require RECEIVER_EXPORTED
        // on Android 14+ to be delivered from system_server; non-system apps cannot spoof them.
        registerReceiver(urx, filter, Context.RECEIVER_EXPORTED)
      } else {
        @Suppress("DEPRECATION")
        registerReceiver(urx, filter)
      }
    } catch (_: Exception) { }
  }

  /** Register battery + cellular signal monitors only while foregrounded so pocket signal jitter never wakes WebView. */
  private fun registerForegroundMonitors() {
    if (foregroundMonitorsRegistered) return
    foregroundMonitorsRegistered = true

    // 1. Battery level + charging state (zero permissions via sticky ACTION_BATTERY_CHANGED)
    try {
      val updateBattery = { intent: Intent? ->
        if (intent != null) {
          val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
          val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100).coerceAtLeast(1)
          val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
          if (level >= 0) {
            devBatteryLevel = ((level * 100) / scale).coerceIn(0, 100)
          }
          devBatteryCharging = status == BatteryManager.BATTERY_STATUS_CHARGING ||
            status == BatteryManager.BATTERY_STATUS_FULL
        }
      }
      val rx = object : BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
          updateBattery(intent)
          pushDeviceStatus()
        }
      }
      batteryReceiver = rx
      val sticky = if (Build.VERSION.SDK_INT >= 33) {
        registerReceiver(rx, IntentFilter(Intent.ACTION_BATTERY_CHANGED), Context.RECEIVER_EXPORTED)
      } else {
        @Suppress("DEPRECATION")
        registerReceiver(rx, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
      }
      updateBattery(sticky)
    } catch (_: Exception) { }

    // 2. Cellular signal bars (API 31+ TelephonyCallback; graceful fallback without runtime permissions)
    try {
      val tm = getSystemService(Context.TELEPHONY_SERVICE) as? TelephonyManager
      if (tm != null) {
        if (Build.VERSION.SDK_INT >= 28) {
          try {
            tm.signalStrength?.let { devCellLevel = it.level.coerceIn(0, 4) }
          } catch (_: Exception) { }
        }
        if (Build.VERSION.SDK_INT >= 31) {
          val cb = object : TelephonyCallback(), TelephonyCallback.SignalStrengthsListener {
            override fun onSignalStrengthsChanged(signalStrength: SignalStrength) {
              devCellLevel = signalStrength.level.coerceIn(0, 4)
              pushDeviceStatus()
            }
          }
          tm.registerTelephonyCallback(mainExecutor, cb)
          telephonyCallback = cb
        }
      }
    } catch (_: Exception) { }
  }

  private fun unregisterForegroundMonitors() {
    if (!foregroundMonitorsRegistered) return
    foregroundMonitorsRegistered = false
    batteryReceiver?.let { rx ->
      try { unregisterReceiver(rx) } catch (_: Exception) { }
    }
    batteryReceiver = null
    if (Build.VERSION.SDK_INT >= 31) {
      (telephonyCallback as? TelephonyCallback)?.let { cb ->
        try {
          (getSystemService(Context.TELEPHONY_SERVICE) as? TelephonyManager)?.unregisterTelephonyCallback(cb)
        } catch (_: Exception) { }
      }
    }
    telephonyCallback = null
  }

  /** True when the optional .HomeLauncher trampoline activity is enabled.
   *
   *  COMPONENT_ENABLED_STATE_DEFAULT means "use the manifest value": a never-toggled
   *  .HomeLauncher declared android:enabled="true" is live and can hold the HOME role,
   *  so treating DEFAULT as disabled made a fresh install report isDefaultHome=false
   *  even when the user had just selected RipleyOS as the system Home app. */
  fun isHomeAliasEnabled(): Boolean {
    return try {
      val cn = ComponentName(packageName, "$packageName.HomeLauncher")
      when (packageManager.getComponentEnabledSetting(cn)) {
        PackageManager.COMPONENT_ENABLED_STATE_ENABLED -> true
        PackageManager.COMPONENT_ENABLED_STATE_DEFAULT -> packageManager.getActivityInfo(cn, 0).enabled
        else -> false
      }
    } catch (_: Exception) {
      false
    }
  }

  /** Complete a deferred .HomeLauncher disable once Android has switched away from RipleyOS as default Home. */
  fun finalizePendingHomeDisable() {
    if (!pendingDisableHomeAlias) return
    pendingDisableHomeAlias = false
    if (!isDefaultHomeLauncher()) {
      try {
        val cn = ComponentName(packageName, "$packageName.HomeLauncher")
        packageManager.setComponentEnabledSetting(
          cn,
          PackageManager.COMPONENT_ENABLED_STATE_DISABLED,
          PackageManager.DONT_KILL_APP
        )
      } catch (_: Exception) { }
    }
  }

  /** True when RipleyOS is both enabled as a Home candidate and selected as Android's default Home launcher. */
  fun isDefaultHomeLauncher(): Boolean {
    if (!isHomeAliasEnabled()) return false
    return try {
      if (Build.VERSION.SDK_INT >= 29) {
        val rm = getSystemService(RoleManager::class.java)
        if (rm != null && rm.isRoleAvailable(RoleManager.ROLE_HOME)) {
          return rm.isRoleHeld(RoleManager.ROLE_HOME)
        }
      }
      val homeIntent = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_HOME)
      val res = if (Build.VERSION.SDK_INT >= 33) {
        packageManager.resolveActivity(
          homeIntent,
          PackageManager.ResolveInfoFlags.of(PackageManager.MATCH_DEFAULT_ONLY.toLong())
        )
      } else {
        @Suppress("DEPRECATION")
        packageManager.resolveActivity(homeIntent, PackageManager.MATCH_DEFAULT_ONLY)
      }
      res?.activityInfo?.packageName == packageName
    } catch (_: Exception) {
      false
    }
  }

  fun applyWebViewProxy(proxyUrl: String?, onDone: (Boolean) -> Unit) {
    if (!WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
      onDone(false)
      return
    }
    val executor = ContextCompat.getMainExecutor(this)
    if (proxyUrl.isNullOrBlank()) {
      ProxyController.getInstance().clearProxyOverride(executor) { onDone(true) }
      return
    }
    try {
      // Tauri's app shell (`https://ros.localhost`, `https://ipc.localhost`, `https://asset.localhost`)
      // is intercepted in-process by `shouldInterceptRequest` (and covered by `*.localhost`).
      // NEVER bypass `127.0.0.1`, `[::1]`, or `localhost`, otherwise untrusted remote scripts
      // inside a WebView could bypass the Tor/SOCKS5 proxy to probe local loopback ports!
      val config = ProxyConfig.Builder()
        .addProxyRule(proxyUrl)
        .addBypassRule("*.localhost")
        .build()
      ProxyController.getInstance().setProxyOverride(config, executor) { onDone(true) }
    } catch (_: Exception) {
      onDone(false)
    }
  }

  private fun isSafeBrowserUrl(raw: String, allowOnion: Boolean): Boolean {
    val u = try { Uri.parse(raw) } catch (_: Exception) { return false }
    val scheme = u.scheme?.lowercase() ?: return false
    if (scheme != "https" && scheme != "http") return false
    if (u.userInfo != null) return false
    val host = u.host?.lowercase()?.trim('[', ']')?.trimEnd('.') ?: return false
    if (host.isEmpty()) return false
    if (host == "localhost" || host.endsWith(".localhost") || host.endsWith(".local") ||
        host.endsWith(".internal") || host.endsWith(".lan")) return false
    if (host.endsWith(".onion")) return allowOnion
    if (scheme != "https") return false
    // Reject decimal/hex/octal integer IP literals (e.g. 2130706433, 0x7f000001)
    if (host.all { it.isDigit() } || host.startsWith("0x")) return false
    // Reject private/loopback IPv4 & IPv6 literals (including ::ffff:127.0.0.1 mapped forms)
    val looksLikeIp = host.contains(':') || host.split('.').all { p -> p.isNotEmpty() && p.all { it.isDigit() } }
    if (looksLikeIp) {
      try {
        val addr = InetAddress.getByName(host)
        if (addr.isAnyLocalAddress || addr.isLoopbackAddress || addr.isLinkLocalAddress ||
            addr.isSiteLocalAddress || addr.isMulticastAddress) {
          return false
        }
        val bytes = addr.address
        // Block CGNAT 100.64.0.0/10 and IPv6 ULA fc00::/7
        if (bytes.size == 4 && (bytes[0].toInt() and 0xFF) == 100 && ((bytes[1].toInt() and 0xC0) == 64)) {
          return false
        }
        if (bytes.size == 16 && ((bytes[0].toInt() and 0xFE) == 0xFC)) {
          return false
        }
      } catch (_: Exception) {
        return false
      }
    }
    return true
  }

  private fun isWalletScheme(raw: String): Boolean {
    val lower = raw.trim().lowercase()
    return lower.startsWith("monero:") || lower.startsWith("bitcoin:") ||
      lower.startsWith("solana:") || lower.startsWith("ethereum:") ||
      lower.startsWith("xmr402:") || lower.startsWith("ripley:") ||
      lower.startsWith("monero-signin:")
  }

  /** RipleyOS's own App-Link origin (`https://app.ros.rip/…`): an OS navigation, never a page. */
  private fun isSelfAppLink(raw: String): Boolean {
    val u = try { Uri.parse(raw) } catch (_: Exception) { return false }
    val scheme = u.scheme?.lowercase() ?: return false
    val host = u.host?.lowercase()?.trimEnd('.') ?: return false
    return (scheme == "https" || scheme == "http") && host == "app.ros.rip"
  }

  private val themeProbeJs = """
    (function(){
      try {
        var metas = document.querySelectorAll('meta[name="theme-color" i]');
        var themeColor = '';
        for (var i = 0; i < metas.length; i++) {
          var m = metas[i];
          var c = (m.getAttribute('content') || '').trim();
          if (!c) continue;
          var media = (m.getAttribute('media') || '').trim();
          if (!media || (window.matchMedia && window.matchMedia(media).matches)) {
            themeColor = c;
            break;
          }
        }
        var pick = function(el) {
          if (!el) return '';
          var bg = getComputedStyle(el).backgroundColor || '';
          if (!bg || bg === 'transparent' || bg === 'rgba(0, 0, 0, 0)') return '';
          var m = bg.match(/rgba?\((\d+),\s*(\d+),\s*(\d+)(?:,\s*([\d.]+))?\)/i);
          if (m && m[4] !== undefined && parseFloat(m[4]) < 0.15) return '';
          return bg;
        };
        var bg = themeColor || pick(document.body) || pick(document.documentElement);
        if (!bg) {
          var cs = (getComputedStyle(document.documentElement).colorScheme || '').toLowerCase();
          bg = cs.indexOf('dark') >= 0 ? '#000000' : '#ffffff';
        }
        return bg;
      } catch (e) {
        return '';
      }
    })();
  """.trimIndent()

  private fun parseCssColorToHexAndDark(raw: String): String? {
    val s = raw.trim().trim('"').trim().lowercase()
    if (s.isEmpty() || s == "null" || s == "undefined" || s == "transparent") return null
    var r = -1
    var g = -1
    var b = -1
    if (s.startsWith("#")) {
      val hex = s.substring(1)
      when (hex.length) {
        3 -> {
          r = hex.substring(0, 1).repeat(2).toIntOrNull(16) ?: return null
          g = hex.substring(1, 2).repeat(2).toIntOrNull(16) ?: return null
          b = hex.substring(2, 3).repeat(2).toIntOrNull(16) ?: return null
        }
        6, 8 -> {
          r = hex.substring(0, 2).toIntOrNull(16) ?: return null
          g = hex.substring(2, 4).toIntOrNull(16) ?: return null
          b = hex.substring(4, 6).toIntOrNull(16) ?: return null
        }
        else -> return null
      }
    } else if (s.startsWith("rgb")) {
      val inner = s.substringAfter('(', "").substringBefore(')', "")
      val parts = inner.split(',', '/', ' ').map { it.trim() }.filter { it.isNotEmpty() }
      if (parts.size < 3) return null
      r = parts[0].toFloatOrNull()?.toInt() ?: return null
      g = parts[1].toFloatOrNull()?.toInt() ?: return null
      b = parts[2].toFloatOrNull()?.toInt() ?: return null
    } else {
      try {
        val c = Color.parseColor(s)
        r = Color.red(c)
        g = Color.green(c)
        b = Color.blue(c)
      } catch (_: Exception) {
        return null
      }
    }
    r = r.coerceIn(0, 255)
    g = g.coerceIn(0, 255)
    b = b.coerceIn(0, 255)
    val hex = String.format("#%02x%02x%02x", r, g, b)
    val lum = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0
    val tone = if (lum < 0.45) "dark" else "light"
    return "$hex|$tone"
  }

  private fun sampleWebViewTheme(view: WebView?, eventSource: String) {
    val wv = view ?: return
    if ((eventSource == "BROWSER_THEME" && wv !== embedWeb) ||
        (eventSource == "XAPP_THEME" && wv !== xappWeb)) return
    wv.evaluateJavascript(themeProbeJs) { result ->
      if (result.isNullOrBlank()) return@evaluateJavascript
      val parsed = parseCssColorToHexAndDark(result) ?: return@evaluateJavascript
      nativeBrowserEvent(eventSource, parsed)
    }
  }

  private fun scheduleThemeSample(view: WebView?, eventSource: String) {
    sampleWebViewTheme(view, eventSource)
    handler.postDelayed({ sampleWebViewTheme(view, eventSource) }, 450)
    handler.postDelayed({ sampleWebViewTheme(view, eventSource) }, 1400)
    handler.postDelayed({ sampleWebViewTheme(view, eventSource) }, 2800)
  }

  // #3911: gestures on a native embed WebView (Pos/Browser/XApp — no DOM parent, so the
  // DOM-root listeners in mobileHomeGestures can never see them). Mirror
  // mobileHomeGestures.resolveSwipeEnd thresholds (CSS px × the SAME density factor `d`
  // the embed bounds use) and forward the recognized action to the DOM via the existing
  // evaluateJavascript + CustomEvent bridge; the ripley-os DOM half owns navBack()/openRecents().
  // Per-view attachment (NOT a dispatchTouchEvent override): the listener exists only on the
  // embed child, so DOM apps keep the existing touch path and cannot double-fire.
  // Returns false in every branch so the embed page still sees every real touch — a
  // vertical scroll inside the embed is never stolen.
  private fun attachEmbedGestureListener(view: View) {
    val d = resources.displayMetrics.density
    var downX = 0f; var downY = 0f; var axis: Int? = null
    view.setOnTouchListener { _, ev ->
      when (ev.actionMasked) {
        android.view.MotionEvent.ACTION_DOWN -> {
          downX = ev.rawX; downY = ev.rawY; axis = null
          false
        }
        android.view.MotionEvent.ACTION_MOVE -> {
          if (axis == null) {
            val x = Math.abs(ev.rawX - downX); val y = Math.abs(ev.rawY - downY)
            if (Math.max(x, y) >= 12 * d) {
              axis = if (x >= y * 1.25f) 1 else if (y >= x * 1.25f) 2 else null
            }
          }
          false
        }
        android.view.MotionEvent.ACTION_UP -> {
          val dx = ev.rawX - downX; val dy = ev.rawY - downY
          val action: String? = when {
            // left-edge swipe right → back (startX ≤ 28, dx > 64, |dy| < 50)
            axis == 1 && downX <= 28 * d && dx > 64 * d && Math.abs(dy) < 50 * d -> "back"
            // top-edge pull down over a window → recents (startY ≤ 70, dy > 64, |dx| < 60)
            axis == 2 && downY <= 70 * d && dy > 64 * d && Math.abs(dx) < 60 * d -> "recents"
            else -> null
          }
          if (action != null) {
            val js = "(function(){try{window.dispatchEvent(new CustomEvent('ros:native-gesture',{detail:{action:'$action'}}));}catch(e){}})()"
            web?.evaluateJavascript(js, null)
          }
          false // never consume: the embed page still sees every touch
        }
        else -> false
      }
    }
  }

  @SuppressLint("SetJavaScriptEnabled")
  private fun sanitizeTabKey(tabId: String?): String {
    val raw = tabId?.trim() ?: ""
    if (raw.isEmpty() || raw == "default") return "default"
    val clean = raw.filter { it.isLetterOrDigit() || it == '-' || it == '_' }.take(32)
    return clean.ifEmpty { "default" }
  }

  private fun destroyEmbedChild(child: WebView) {
    try {
      child.stopLoading()
      child.clearCache(true)
      child.webViewClient = WebViewClient()
      child.webChromeClient = null
      child.loadUrl("about:blank")
      (child.parent as? ViewGroup)?.removeView(child)
      child.destroy()
    } catch (_: Exception) { }
  }

  fun embedOpen(url: String, x: Double, y: Double, w: Double, h: Double, bg: String?, zoom: Double?, allowOnion: Boolean, tabId: String? = null, onDone: (Result<Unit>) -> Unit) {
    if (!isSafeBrowserUrl(url, allowOnion)) {
      onDone(Result.failure(IllegalArgumentException("Blocked URL for embedded browser")))
      return
    }
    val tabKey = sanitizeTabKey(tabId)
    runOnUiThread {
      try {
        val root = findViewById<FrameLayout>(android.R.id.content)
        embedTabs.remove(tabKey)?.let { destroyEmbedChild(it) }
        if (embedTabs.size >= 6) {
          val evictKey = embedTabs.keys.firstOrNull { it != tabKey }
          if (evictKey != null) {
            embedTabs.remove(evictKey)?.let { destroyEmbedChild(it) }
            nativeBrowserEvent("BROWSER_TAB_HIBERNATED", evictKey)
          }
        }
        embedTabs.values.forEach { it.visibility = View.GONE }
        val child = WebView(this).apply {
          settings.javaScriptEnabled = true
          settings.domStorageEnabled = true
          settings.allowFileAccess = false
          settings.allowContentAccess = false
          settings.mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
          settings.useWideViewPort = true
          settings.loadWithOverviewMode = false
          settings.setSupportMultipleWindows(true)
          setInitialScale(0)
          enableWebAuthn(settings)
          if (zoom != null && zoom > 0.2 && zoom <= 3.0) {
            settings.textZoom = (zoom * 100.0).toInt().coerceIn(50, 250)
          }
          if (!bg.isNullOrBlank()) {
            val rgb = bg.split(",").mapNotNull { it.trim().toIntOrNull() }
            if (rgb.size >= 3) {
              setBackgroundColor(Color.rgb(rgb[0].coerceIn(0, 255), rgb[1].coerceIn(0, 255), rgb[2].coerceIn(0, 255)))
            }
          }
          webChromeClient = object : WebChromeClient() {
            override fun onPermissionRequest(request: PermissionRequest?) {
              if (request == null) return
              val origin = request.origin?.toString() ?: ""
              val wantsVideo = request.resources.contains(PermissionRequest.RESOURCE_VIDEO_CAPTURE)
              if (origin.startsWith("https://") && wantsVideo) {
                if (ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                  request.grant(arrayOf(PermissionRequest.RESOURCE_VIDEO_CAPTURE))
                } else {
                  pendingCameraRequest?.deny()
                  pendingCameraRequest = request
                  suppressNextAutoLock = true
                  cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
                }
              } else {
                request.deny()
              }
            }

            override fun onShowFileChooser(
              w: WebView?,
              filePathCallback: ValueCallback<Array<Uri>>?,
              fileChooserParams: FileChooserParams?
            ): Boolean {
              if (filePathCallback == null) return false
              pendingEmbedFileChooser?.onReceiveValue(null)
              pendingEmbedFileChooser = filePathCallback
              return try {
                val intent = fileChooserParams?.createIntent() ?: Intent(Intent.ACTION_GET_CONTENT).apply {
                  addCategory(Intent.CATEGORY_OPENABLE)
                  type = "*/*"
                }
                suppressNextAutoLock = true
                embedFileChooserLauncher.launch(intent)
                true
              } catch (_: Exception) {
                pendingEmbedFileChooser = null
                false
              }
            }

            override fun onReceivedTitle(view: WebView?, title: String?) {
              super.onReceivedTitle(view, title)
              val u = view?.url ?: ""
              if (u.isNotBlank() || !title.isNullOrBlank()) {
                val payload = JSONObject().put("tabId", tabKey).put("url", u).put("title", title ?: "").toString()
                nativeBrowserEvent("BROWSER_META", payload)
              }
            }

            override fun onCreateWindow(view: WebView?, isDialog: Boolean, isUserGesture: Boolean, resultMsg: Message?): Boolean {
              if (!isUserGesture || view == null) return false
              val target = view.hitTestResult.extra
              if (!target.isNullOrBlank()) {
                if (isSelfAppLink(target)) {
                  nativeBrowserEvent("DEEP_LINK", target)
                  return true
                }
                if (isWalletScheme(target)) {
                  nativeBrowserEvent("BROWSER_URI", target)
                  return true
                }
                if (isSafeBrowserUrl(target, allowOnion)) {
                  nativeBrowserEvent("BROWSER_NEW_TAB", target)
                  return true
                }
              }
              return false
            }
          }
          webViewClient = object : WebViewClient() {
            private fun emitLoad(phase: String, u: String?) {
              if (u.isNullOrBlank()) return
              val msg = if (tabKey == "default") "$phase|$u" else "@$tabKey|$phase|$u"
              nativeBrowserEvent("BROWSER_LOAD", msg)
            }
            override fun onPageStarted(view: WebView?, u: String?, favicon: android.graphics.Bitmap?) {
              emitLoad("start", u)
            }
            override fun onPageFinished(view: WebView?, u: String?) {
              emitLoad("end", u)
              scheduleThemeSample(view, "BROWSER_THEME")
            }
            override fun doUpdateVisitedHistory(view: WebView?, u: String?, isReload: Boolean) {
              super.doUpdateVisitedHistory(view, u, isReload)
              if (!u.isNullOrBlank()) {
                emitLoad("end", u)
                val payload = JSONObject().put("tabId", tabKey).put("url", u).put("title", view?.title ?: "").toString()
                nativeBrowserEvent("BROWSER_META", payload)
              }
              scheduleThemeSample(view, "BROWSER_THEME")
            }
            override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean {
              val target = request?.url?.toString() ?: return true
              if (isWalletScheme(target)) {
                if (request.hasGesture()) {
                  nativeBrowserEvent("BROWSER_URI", target)
                }
                return true
              }
              if (isSelfAppLink(target)) {
                if (request.isForMainFrame && (request.hasGesture() || request.isRedirect)) {
                  nativeBrowserEvent("DEEP_LINK", target)
                }
                return true
              }
              return !isSafeBrowserUrl(target, allowOnion)
            }
            override fun shouldInterceptRequest(view: WebView?, request: WebResourceRequest?): WebResourceResponse? {
              val target = request?.url?.toString() ?: return null
              val lower = target.lowercase()
              if (lower.startsWith("data:") || lower.startsWith("blob:")) return null
              if (!isSafeBrowserUrl(target, allowOnion)) {
                return WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))
              }
              return null
            }
          }
        }
        val d = resources.displayMetrics.density
        val lp = FrameLayout.LayoutParams(
          (w * d).toInt().coerceAtLeast(1),
          (h * d).toInt().coerceAtLeast(1)
        ).apply {
          leftMargin = (x * d).toInt().coerceAtLeast(0)
          topMargin = (y * d).toInt().coerceAtLeast(0)
        }
        root.addView(child, lp)
        embedTabs[tabKey] = child
        activeEmbedTabKey = tabKey
        attachEmbedGestureListener(child)
        child.loadUrl(url)
        onDone(Result.success(Unit))
      } catch (e: Exception) {
        onDone(Result.failure(e))
      }
    }
  }

  private fun resolveEmbedTab(tabId: String?): WebView? {
    val key = if (tabId.isNullOrBlank()) activeEmbedTabKey else sanitizeTabKey(tabId)
    return embedTabs[key]
  }

  fun embedBounds(x: Double, y: Double, w: Double, h: Double, tabId: String? = null) {
    runOnUiThread {
      val targets = if (tabId.isNullOrBlank()) embedTabs.values.toList() else listOfNotNull(resolveEmbedTab(tabId))
      val d = resources.displayMetrics.density
      for (child in targets) {
        val lp = (child.layoutParams as? FrameLayout.LayoutParams) ?: FrameLayout.LayoutParams(1, 1)
        lp.width = (w * d).toInt().coerceAtLeast(1)
        lp.height = (h * d).toInt().coerceAtLeast(1)
        lp.leftMargin = (x * d).toInt().coerceAtLeast(0)
        lp.topMargin = (y * d).toInt().coerceAtLeast(0)
        child.layoutParams = lp
      }
    }
  }

  fun embedNavigate(url: String, allowOnion: Boolean, tabId: String? = null, onDone: (Result<Unit>) -> Unit) {
    if (!isSafeBrowserUrl(url, allowOnion)) {
      onDone(Result.failure(IllegalArgumentException("Blocked URL for embedded browser")))
      return
    }
    runOnUiThread {
      val child = resolveEmbedTab(tabId)
      if (child == null) {
        onDone(Result.failure(IllegalStateException("Embedded browser not open")))
      } else {
        child.loadUrl(url)
        onDone(Result.success(Unit))
      }
    }
  }

  fun embedVisible(visible: Boolean, tabId: String? = null) {
    runOnUiThread {
      if (tabId.isNullOrBlank()) {
        if (!visible) {
          embedTabs.values.forEach { it.visibility = View.GONE }
        } else {
          embedWeb?.visibility = View.VISIBLE
        }
        return@runOnUiThread
      }
      val key = sanitizeTabKey(tabId)
      val target = embedTabs[key] ?: return@runOnUiThread
      if (visible) {
        embedTabs.forEach { (k, wv) ->
          wv.visibility = if (k == key) View.VISIBLE else View.GONE
        }
        embedTabs.remove(key)
        embedTabs[key] = target
        activeEmbedTabKey = key
      } else {
        target.visibility = View.GONE
      }
    }
  }

  fun embedZoom(zoom: Double, tabId: String? = null) {
    runOnUiThread {
      val targets = if (tabId.isNullOrBlank()) embedTabs.values.toList() else listOfNotNull(resolveEmbedTab(tabId))
      val pct = (zoom * 100.0).toInt().coerceIn(50, 250)
      targets.forEach { it.settings.textZoom = pct }
    }
  }

  fun embedHistory(action: String, tabId: String? = null, onDone: (Boolean) -> Unit) {
    runOnUiThread {
      val child = resolveEmbedTab(tabId)
      if (child == null) {
        onDone(false)
        return@runOnUiThread
      }
      val moved = when (action) {
        "back" -> if (child.canGoBack()) { child.goBack(); true } else false
        "forward" -> if (child.canGoForward()) { child.goForward(); true } else false
        "reload" -> { child.reload(); true }
        else -> false
      }
      onDone(moved)
    }
  }

  fun embedStop(tabId: String? = null) {
    runOnUiThread {
      resolveEmbedTab(tabId)?.stopLoading()
    }
  }

  fun embedFind(query: String, backwards: Boolean, tabId: String? = null) {
    runOnUiThread {
      val child = resolveEmbedTab(tabId) ?: return@runOnUiThread
      if (query.isEmpty()) {
        child.clearMatches()
      } else {
        child.findAllAsync(query)
        child.findNext(!backwards)
      }
    }
  }

  fun embedClearData() {
    runOnUiThread {
      embedTabs.values.forEach { child ->
        child.stopLoading()
        child.clearCache(true)
        child.clearHistory()
        child.clearFormData()
      }
      embedClose(null)
    }
  }

  fun embedClose(tabId: String? = null) {
    runOnUiThread {
      if (!tabId.isNullOrBlank()) {
        val key = sanitizeTabKey(tabId)
        embedTabs.remove(key)?.let { destroyEmbedChild(it) }
        return@runOnUiThread
      }
      pendingEmbedFileChooser?.onReceiveValue(null)
      pendingEmbedFileChooser = null
      val all = embedTabs.values.toList()
      embedTabs.clear()
      all.forEach { destroyEmbedChild(it) }
      activeEmbedTabKey = "default"
    }
  }

  // ── Built-in X App Overlay WebView (independent from Browser's embedWeb) ──

  private fun isXHost(host: String): Boolean {
    val h = host.trimEnd('.').lowercase()
    return h == "x.com" || h == "twitter.com" || h.endsWith(".x.com") || h.endsWith(".twitter.com")
  }

  private fun isXTopLevelHost(host: String): Boolean {
    val h = host.trimEnd('.').lowercase()
    return isXHost(h) || h == "twimg.com" || h.endsWith(".twimg.com") ||
      h == "accounts.google.com" || h == "appleid.apple.com"
  }

  private fun isHttpsXUrl(raw: String?): Boolean {
    if (raw.isNullOrBlank()) return false
    val u = try { Uri.parse(raw) } catch (_: Exception) { return false }
    return u.scheme?.lowercase() == "https" && u.userInfo == null && u.host?.let { isXHost(it) } == true
  }

  private inner class XappJsBridge {
    @JavascriptInterface
    fun post(idStr: String, request: String) {
      val callId = idStr.toLongOrNull() ?: return
      if (request.length > 16384) return
      runOnUiThread {
        val currentUrl = xappWeb?.url
        if (isHttpsXUrl(currentUrl)) {
          nativeXappBridge(callId, request)
        }
      }
    }
  }

  private val xappBridgeShim = """
    (function(){
      if (window !== window.top || window.__ripleyXBridgeReady) return;
      window.__ripleyXBridgeReady = true;
      var nextId = 1, pending = new Map();
      window.__ripleyXBridgeDeliver = function(id, answer) {
        var entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        clearTimeout(entry.t);
        entry.resolve(answer);
      };
      var inv = function(cmd, args) {
        if (cmd !== 'xapp_bridge') return Promise.reject(new Error('not allowed'));
        if (!window.__RipleyXBridge || typeof window.__RipleyXBridge.post !== 'function') {
          return Promise.reject(new Error('bridge unavailable'));
        }
        var req = args && typeof args.request === 'string' ? args.request : '';
        if (req.length > 16384) return Promise.reject(new Error('request too large'));
        var id = nextId++;
        return new Promise(function(resolve, reject) {
          var t = setTimeout(function() { pending.delete(id); reject(new Error('RipleyOS didn’t answer')); }, 300000);
          pending.set(id, { resolve: resolve, reject: reject, t: t });
          try { window.__RipleyXBridge.post(String(id), req); }
          catch (e) { pending.delete(id); clearTimeout(t); reject(e); }
        });
      };
      window.__TAURI_INTERNALS__ = { invoke: inv };
    })();
  """.trimIndent()

  @SuppressLint("SetJavaScriptEnabled")
  fun xappOpen(
    url: String,
    script: String?,
    x: Double,
    y: Double,
    w: Double,
    h: Double,
    bg: String?,
    zoom: Double?,
    onDone: (Result<Unit>) -> Unit
  ) {
    if (!isHttpsXUrl(url)) {
      onDone(Result.failure(IllegalArgumentException("The X app only opens x.com.")))
      return
    }
    runOnUiThread {
      try {
        val root = findViewById<FrameLayout>(android.R.id.content)
        xappWeb?.let { old ->
          (old.parent as? ViewGroup)?.removeView(old)
          old.destroy()
        }
        val child = WebView(this).apply {
          settings.javaScriptEnabled = true
          settings.domStorageEnabled = true
          settings.allowFileAccess = false
          settings.allowContentAccess = false
          settings.mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
          settings.useWideViewPort = true
          settings.loadWithOverviewMode = true
          settings.mediaPlaybackRequiresUserGesture = false
          settings.setSupportMultipleWindows(true)
          if (zoom != null && zoom > 0.2 && zoom <= 3.0) {
            settings.textZoom = (zoom * 100.0).toInt().coerceIn(50, 250)
          }
          if (!bg.isNullOrBlank()) {
            val rgb = bg.split(",").mapNotNull { it.trim().toIntOrNull() }
            if (rgb.size >= 3) {
              setBackgroundColor(Color.rgb(rgb[0].coerceIn(0, 255), rgb[1].coerceIn(0, 255), rgb[2].coerceIn(0, 255)))
            }
          }
          CookieManager.getInstance().setAcceptCookie(true)
          CookieManager.getInstance().setAcceptThirdPartyCookies(this, true)
          addJavascriptInterface(XappJsBridge(), "__RipleyXBridge")

          val docStartScript = if (!script.isNullOrBlank()) {
            "$xappBridgeShim\n$script"
          } else {
            xappBridgeShim
          }
          if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
            WebViewCompat.addDocumentStartJavaScript(
              this,
              docStartScript,
              setOf("https://x.com", "https://*.x.com", "https://twitter.com", "https://*.twitter.com")
            )
          }

          setDownloadListener { _, _, _, _, _ ->
            nativeBrowserEvent("XAPP_NOTE", "download")
          }

          webChromeClient = object : WebChromeClient() {
            override fun onCreateWindow(view: WebView?, isDialog: Boolean, isUserGesture: Boolean, resultMsg: Message?): Boolean {
              if (view == null) return false
              val extra = view.hitTestResult.extra
              if (!extra.isNullOrBlank()) {
                val u = try { Uri.parse(extra) } catch (_: Exception) { null }
                val scheme = u?.scheme?.lowercase()
                val host = u?.host?.lowercase() ?: ""
                if (scheme == "https" && isXHost(host)) {
                  view.loadUrl(extra)
                } else if (scheme == "http" && isXHost(host)) {
                  view.loadUrl(extra.replaceFirst("http://", "https://", ignoreCase = true))
                } else if (scheme == "https" || scheme == "http") {
                  nativeBrowserEvent("XAPP_EXTERNAL", extra)
                }
                return true
              }
              return false
            }
          }

          webViewClient = object : WebViewClient() {
            override fun onPageStarted(view: WebView?, u: String?, favicon: android.graphics.Bitmap?) {
              if (!u.isNullOrBlank()) nativeBrowserEvent("XAPP_LOAD", "start|$u")
            }
            override fun onPageFinished(view: WebView?, u: String?) {
              if (!u.isNullOrBlank()) nativeBrowserEvent("XAPP_LOAD", "end|$u")
              scheduleThemeSample(view, "XAPP_THEME")
            }
            override fun doUpdateVisitedHistory(view: WebView?, u: String?, isReload: Boolean) {
              super.doUpdateVisitedHistory(view, u, isReload)
              scheduleThemeSample(view, "XAPP_THEME")
            }
            override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean {
              val target = request?.url?.toString() ?: return true
              if (isWalletScheme(target)) {
                if (request.hasGesture()) {
                  nativeBrowserEvent("XAPP_URI", target)
                }
                return true
              }
              val u = request.url ?: return true
              val scheme = u.scheme?.lowercase() ?: return true
              val host = u.host?.lowercase() ?: ""
              if (scheme == "http" && isXHost(host)) {
                view?.loadUrl(target.replaceFirst("http://", "https://", ignoreCase = true))
                return true
              }
              if (scheme == "https" && isXTopLevelHost(host)) {
                return false
              }
              if (scheme == "https" || scheme == "http") {
                if (request.isForMainFrame) {
                  nativeBrowserEvent("XAPP_EXTERNAL", target)
                  return true
                }
                return !isSafeBrowserUrl(target, false)
              }
              return true
            }
            override fun shouldInterceptRequest(view: WebView?, request: WebResourceRequest?): WebResourceResponse? {
              val target = request?.url?.toString() ?: return null
              val lower = target.lowercase()
              if (lower.startsWith("data:") || lower.startsWith("blob:")) return null
              if (!isSafeBrowserUrl(target, false)) {
                return WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))
              }
              return null
            }
          }
        }
        val d = resources.displayMetrics.density
        val lp = FrameLayout.LayoutParams(
          (w * d).toInt().coerceAtLeast(1),
          (h * d).toInt().coerceAtLeast(1)
        ).apply {
          leftMargin = (x * d).toInt().coerceAtLeast(0)
          topMargin = (y * d).toInt().coerceAtLeast(0)
        }
        root.addView(child, lp)
        xappWeb = child
        attachEmbedGestureListener(child) // #3911 native-half gesture forward
        child.loadUrl(url)
        onDone(Result.success(Unit))
      } catch (e: Exception) {
        onDone(Result.failure(e))
      }
    }
  }

  fun xappBounds(x: Double, y: Double, w: Double, h: Double) {
    runOnUiThread {
      val child = xappWeb ?: return@runOnUiThread
      val d = resources.displayMetrics.density
      val lp = (child.layoutParams as? FrameLayout.LayoutParams) ?: FrameLayout.LayoutParams(1, 1)
      lp.width = (w * d).toInt().coerceAtLeast(1)
      lp.height = (h * d).toInt().coerceAtLeast(1)
      lp.leftMargin = (x * d).toInt().coerceAtLeast(0)
      lp.topMargin = (y * d).toInt().coerceAtLeast(0)
      child.layoutParams = lp
    }
  }

  fun xappNavigate(url: String, onDone: (Result<Unit>) -> Unit) {
    if (!isHttpsXUrl(url)) {
      onDone(Result.failure(IllegalArgumentException("The X app only opens x.com.")))
      return
    }
    runOnUiThread {
      val child = xappWeb
      if (child == null) {
        onDone(Result.failure(IllegalStateException("X view not open")))
      } else {
        child.loadUrl(url)
        onDone(Result.success(Unit))
      }
    }
  }

  fun xappVisible(visible: Boolean) {
    runOnUiThread {
      xappWeb?.visibility = if (visible) View.VISIBLE else View.GONE
    }
  }

  fun xappZoom(zoom: Double) {
    runOnUiThread {
      xappWeb?.settings?.textZoom = (zoom * 100.0).toInt().coerceIn(50, 250)
    }
  }

  fun xappHistory(action: String) {
    runOnUiThread {
      val child = xappWeb ?: return@runOnUiThread
      when (action) {
        "reload" -> child.reload()
        "back" -> if (child.canGoBack()) child.goBack()
        "forward" -> if (child.canGoForward()) child.goForward()
      }
    }
  }

  fun xappEval(js: String) {
    runOnUiThread {
      val child = xappWeb ?: return@runOnUiThread
      if (isHttpsXUrl(child.url)) {
        child.evaluateJavascript(js, null)
      }
    }
  }

  fun xappClose() {
    runOnUiThread {
      xappWeb?.let { child ->
        child.stopLoading()
        child.removeJavascriptInterface("__RipleyXBridge")
        child.webViewClient = WebViewClient()
        child.webChromeClient = null
        child.loadUrl("about:blank")
        (child.parent as? ViewGroup)?.removeView(child)
        child.destroy()
      }
      xappWeb = null
    }
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    webViewCreatedProcessWide = true
    web = webView
    // Match the active ROS surface color immediately so Chromium never flashes default opaque
    // white (#FFFFFF) behind the DOM on initial attach or when resuming from another app.
    webView.setBackgroundColor(themeSurfaceColor())
    // Tauri's default Android WebView can keep a desktop-ish 800x600@1x layout viewport
    // (ignoring width=device-width) even on a 448dp phone. Make the real phone viewport win.
    webView.settings.apply {
      useWideViewPort = true
      loadWithOverviewMode = false
      setSupportZoom(false)
      builtInZoomControls = false
      displayZoomControls = false
      textZoom = 100
      mediaPlaybackRequiresUserGesture = false
      setSupportMultipleWindows(true)
      enableWebAuthn(this)
    }
    webView.setInitialScale(0)

    // Preserve Tauri's file-chooser WebChromeClient while adding camera QR permissions
    // (strictly gated to https://ros.localhost) and target="_blank" external handoff.
    val delegate = if (Build.VERSION.SDK_INT >= 26) webView.webChromeClient else null
    webView.webChromeClient = object : WebChromeClient() {
      override fun onShowFileChooser(
        w: WebView?,
        filePathCallback: ValueCallback<Array<Uri>>?,
        fileChooserParams: FileChooserParams?
      ): Boolean {
        suppressNextAutoLock = true
        return delegate?.onShowFileChooser(w, filePathCallback, fileChooserParams) ?: false
      }

      override fun onJsAlert(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean {
        return delegate?.onJsAlert(view, url, message, result) ?: super.onJsAlert(view, url, message, result)
      }

      override fun onJsConfirm(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean {
        return delegate?.onJsConfirm(view, url, message, result) ?: super.onJsConfirm(view, url, message, result)
      }

      override fun onJsPrompt(
        view: WebView?,
        url: String?,
        message: String?,
        defaultValue: String?,
        result: JsPromptResult?
      ): Boolean {
        return delegate?.onJsPrompt(view, url, message, defaultValue, result)
          ?: super.onJsPrompt(view, url, message, defaultValue, result)
      }

      override fun onConsoleMessage(consoleMessage: ConsoleMessage?): Boolean {
        return delegate?.onConsoleMessage(consoleMessage) ?: super.onConsoleMessage(consoleMessage)
      }

      override fun onReceivedTitle(view: WebView?, title: String?) {
        delegate?.onReceivedTitle(view, title)
      }

      override fun onProgressChanged(view: WebView?, newProgress: Int) {
        delegate?.onProgressChanged(view, newProgress)
      }

      override fun onPermissionRequest(request: PermissionRequest?) {
        if (request == null) return
        val origin = request.origin?.toString() ?: ""
        val wantsVideo = request.resources.contains(PermissionRequest.RESOURCE_VIDEO_CAPTURE)
        // Only grant camera to RipleyOS itself or cross-origin HTTPS remote apps whose iframe
        // explicitly delegated `allow="camera"` (opaque-origin SandboxFrames have origin "null").
        if ((origin == "https://ros.localhost" || origin.startsWith("https://")) && wantsVideo) {
          if (ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            request.grant(arrayOf(PermissionRequest.RESOURCE_VIDEO_CAPTURE))
          } else {
            pendingCameraRequest?.deny()
            pendingCameraRequest = request
            suppressNextAutoLock = true
            cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
          }
        } else {
          request.deny()
        }
      }

      override fun onCreateWindow(view: WebView?, isDialog: Boolean, isUserGesture: Boolean, resultMsg: Message?): Boolean {
        if (!isUserGesture || view == null) return false
        val hit = view.hitTestResult
        val target = hit.extra
        if (!target.isNullOrBlank() && (target.startsWith("https://") || target.startsWith("http://"))) {
          try {
            startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(target)))
          } catch (_: Exception) { }
          return true
        }
        return false
      }
    }
    pushInsets()

    // Tauri installs its RustWebViewClient *after* this callback returns, so defer one main-loop
    // turn: the wrapper then delegates to the real client and keeps request handling intact.
    webView.post { installClientCachePolicy(webView, 0) }
    // If the page never reports a finished load, still run the bounded pump.
    handler.postDelayed({ startBootPump() }, 4000)
  }

  /**
   * Two launch-time fixes layered over Tauri's generated RustWebViewClient:
   *
   *  - The generated client stamps every intercepted response with `Cache-Control: no-store`,
   *    discarding the Rust handler's long-lived policy for content-hashed /assets files.
   *    Re-apply it so the WebView can reuse the JS/CSS (and its V8 code cache) across cold
   *    starts instead of re-downloading/re-parsing the whole first-screen bundle each launch.
   *    Entry HTML, the boot shim and SPA fallbacks stay no-store, so an OTA still applies.
   *  - Start the boot pump from onPageFinished instead of onCreate, keeping its periodic
   *    evaluateJavascript pushes off the critical first-screen parse window.
   *
   * The real client is captured once and every callback it overrides is forwarded.
   */
  private fun installClientCachePolicy(webView: WebView, attempt: Int) {
    if (clientCachePolicyInstalled) return
    val base = webView.webViewClient
    if (base == null || base.javaClass.simpleName != "RustWebViewClient") {
      if (attempt < 5) webView.post { installClientCachePolicy(webView, attempt + 1) }
      return
    }
    clientCachePolicyInstalled = true
    webView.webViewClient = object : WebViewClient() {
      override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
        val response = base.shouldInterceptRequest(view, request) ?: return null
        val path = request.url?.path ?: return response
        if (isImmutableAssetPath(path) && response.statusCode == 200) {
          try {
            val headers = HashMap<String, String>(response.responseHeaders ?: emptyMap())
            headers["Cache-Control"] = IMMUTABLE_ASSET_CACHE
            response.responseHeaders = headers
          } catch (_: Exception) { /* keep the original response */ }
        }
        return response
      }

      override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean =
        base.shouldOverrideUrlLoading(view, request)

      override fun onPageStarted(view: WebView, url: String, favicon: Bitmap?) =
        base.onPageStarted(view, url, favicon)

      override fun onPageFinished(view: WebView, url: String) {
        base.onPageFinished(view, url)
        if (!firstPageFinished) {
          firstPageFinished = true
          // Swap the cold-boot skeleton drawable for a flat theme-matched background once
          // the WebView has painted, so returning Home from another app never flashes it.
          handler.postDelayed({ syncSurfaceBackground() }, 150)
        }
        startBootPump()
      }

      override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) =
        base.onReceivedError(view, request, error)
    }
  }

  /** Vite content-hashed build output lives under /assets/ and is safe to cache forever. */
  private fun isImmutableAssetPath(path: String): Boolean =
    path.startsWith("/assets/") && path.substringAfterLast('/').contains('.')

  private fun enableWebAuthn(settings: WebSettings) {
    if (WebViewFeature.isFeatureSupported(WebViewFeature.WEB_AUTHENTICATION)) {
      WebSettingsCompat.setWebAuthenticationSupport(
        settings,
        WebSettingsCompat.WEB_AUTHENTICATION_SUPPORT_FOR_APP
      )
    }
  }

  private fun pushInsets(force: Boolean = false) {
    val w = web ?: return
    val d = resources.displayMetrics.density
    val nav = if (navBarModeResId > 0 && resources.getInteger(navBarModeResId) == 2) "gestures" else "buttons"
    val key = "$insetTop,$insetBottom,$insetLeft,$insetRight,$cutoutTop,$cutoutCenterWidth,$cutoutLeftPad,$cutoutRightPad,$immersiveStatusBar,$nav"
    if (!force && key == lastPushedInsetsKey) return
    lastPushedInsetsKey = key
    val barAttr = if (immersiveStatusBar) {
      "r.setAttribute('data-ros-statusbar','1');"
    } else {
      "r.removeAttribute('data-ros-statusbar');"
    }
    val js = "(function(){var r=document.documentElement;if(!r)return;" +
      "r.style.setProperty('--sa-t','${insetTop / d}px');" +
      "r.style.setProperty('--sa-b','${insetBottom / d}px');" +
      "r.style.setProperty('--sa-l','${insetLeft / d}px');" +
      "r.style.setProperty('--sa-r','${insetRight / d}px');" +
      "r.style.setProperty('--cutout-t','${cutoutTop / d}px');" +
      "r.style.setProperty('--cutout-w','${cutoutCenterWidth / d}px');" +
      "r.style.setProperty('--cutout-l','${cutoutLeftPad / d}px');" +
      "r.style.setProperty('--cutout-r','${cutoutRightPad / d}px');" +
      barAttr +
      "r.setAttribute('data-system-nav','$nav');})()"
    w.evaluateJavascript(js, null)
  }

  private fun resolveShareTarget(intent: Intent): String {
    val cls = intent.component?.className ?: ""
    return when {
      cls.endsWith(".ShareToChat") -> "chat"
      cls.endsWith(".ShareToDeadDrop") -> "deaddrop"
      cls.endsWith(".ShareToNotepad") -> "notepad"
      cls.endsWith(".ShareToTranslator") -> "translator"
      else -> "nostr"
    }
  }

  private fun extractAppRosSoloApp(uri: Uri): String? {
    val host = uri.host?.lowercase() ?: return null
    if (host != "app.ros.rip") return null
    val qApp = uri.getQueryParameter("app")?.trim()?.lowercase()
    if (!qApp.isNullOrBlank() && Regex("^[a-z0-9_-]{1,32}$").matches(qApp)) {
      return qApp
    }
    val segs = uri.pathSegments ?: emptyList()
    if (segs.isEmpty()) return null
    val langs = setOf("en", "zh", "ja", "es", "ru", "fa")
    val first = segs[0].lowercase()
    val candidate = if (first in langs) segs.getOrNull(1)?.lowercase() else first
    if (candidate.isNullOrBlank() || candidate == "index.html") return null
    return if (Regex("^[a-z0-9_-]{1,32}$").matches(candidate)) candidate else null
  }

  private fun handleShareIntent(intent: Intent, coldStart: Boolean) {
    val target = resolveShareTarget(intent)
    if (coldStart) {
      nativeSetLaunchSoloApp(target)
    }
    val title = intent.getStringExtra(Intent.EXTRA_SUBJECT)?.trim()?.take(256) ?: ""
    val text = intent.getStringExtra(Intent.EXTRA_TEXT)?.take(131072) ?: ""
    val mime = intent.type?.trim()?.take(128) ?: "text/plain"
    @Suppress("DEPRECATION")
    val streamUri: Uri? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
    } else {
      intent.getParcelableExtra(Intent.EXTRA_STREAM)
    }
    if (streamUri == null) {
      if (text.isBlank() && title.isBlank()) return
      val payload = JSONObject().apply {
        put("target", target)
        if (title.isNotEmpty()) put("title", title)
        if (text.isNotEmpty()) put("text", text)
        put("mime", mime)
      }.toString()
      nativeShareInbox(payload)
      return
    }
    shareIoExecutor.execute {
      try {
        val resolvedMime = contentResolver.getType(streamUri)?.take(128) ?: mime
        var fileName = "shared"
        try {
          contentResolver.query(streamUri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) {
              val idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
              if (idx >= 0) {
                val n = c.getString(idx)?.trim()
                if (!n.isNullOrBlank()) fileName = n.take(120)
              }
            }
          }
        } catch (_: Exception) { }
        val maxBytes = 8 * 1024 * 1024
        val baos = ByteArrayOutputStream()
        contentResolver.openInputStream(streamUri)?.use { input ->
          val buf = ByteArray(16384)
          var total = 0
          while (true) {
            val n = input.read(buf)
            if (n <= 0) break
            if (total + n > maxBytes) {
              baos.reset()
              break
            }
            baos.write(buf, 0, n)
            total += n
          }
        }
        val bytes = baos.toByteArray()
        val payload = JSONObject().apply {
          put("target", target)
          if (title.isNotEmpty()) put("title", title)
          if (text.isNotEmpty()) put("text", text)
          put("mime", resolvedMime)
          if (bytes.isNotEmpty()) {
            put("fileName", fileName)
            put("fileBase64", Base64.encodeToString(bytes, Base64.NO_WRAP))
          }
        }.toString()
        nativeShareInbox(payload)
      } catch (_: Exception) {
        if (text.isNotBlank() || title.isNotBlank()) {
          val fallback = JSONObject().apply {
            put("target", target)
            if (title.isNotEmpty()) put("title", title)
            if (text.isNotEmpty()) put("text", text)
            put("mime", mime)
          }.toString()
          nativeShareInbox(fallback)
        }
      }
    }
  }

  private fun handleLaunchIntent(intent: Intent?, coldStart: Boolean) {
    if (intent == null) return
    if (intent.action == Intent.ACTION_SEND) {
      handleShareIntent(intent, coldStart)
      return
    }
    val isHomeLaunch = intent.getBooleanExtra(EXTRA_HOME_LAUNCH, false) ||
      (intent.action == Intent.ACTION_MAIN && intent.hasCategory(Intent.CATEGORY_HOME))
    if (isHomeLaunch) {
      intent.removeExtra(EXTRA_HOME_LAUNCH)
      if (!coldStart) {
        embedClose()
        xappClose()
        web?.evaluateJavascript(
          "(function(){try{window.__rosSystemHome&&window.__rosSystemHome();}catch(e){}})()",
          null
        )
      }
      return
    }
    val dataUri = intent.data
    val uri = dataUri?.toString()
    val soloExtra = intent.getStringExtra("ripley_solo_app")
    if (coldStart) {
      if (!soloExtra.isNullOrBlank()) {
        nativeSetLaunchSoloApp(soloExtra)
        return
      }
      if (!uri.isNullOrBlank()) {
        val m = Regex("^ripley://solo/([a-zA-Z0-9_-]+(?:/[a-zA-Z0-9._~:/@-]*)?)(?:[?#].*)?$").matchEntire(uri.trim())
        if (m != null) {
          nativeSetLaunchSoloApp(m.groupValues[1])
          return
        }
        if (dataUri != null && dataUri.host.equals("app.ros.rip", ignoreCase = true)) {
          extractAppRosSoloApp(dataUri)?.let { nativeSetLaunchSoloApp(it) }
          nativeDeepLink(uri)
          return
        }
        nativeDeepLink(uri)
      }
    } else {
      if (!soloExtra.isNullOrBlank()) {
        nativeDeepLink("ripley://solo/$soloExtra")
      } else if (!uri.isNullOrBlank()) {
        nativeDeepLink(uri)
      }
    }
  }

  private fun registerNetworkMonitor() {
    try {
      val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
      updateNetworkFromCaps(cm.getNetworkCapabilities(cm.activeNetwork))
      val req = NetworkRequest.Builder()
        .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
        .build()
      val cb = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
          updateNetworkFromCaps(cm.getNetworkCapabilities(network))
          pushDeviceStatus()
          if (hasSeenNetwork) {
            if (isForeground) {
              nativeNetworkChanged()
            } else {
              // Defer Tor circuit rebuild until the user returns so pocket handoffs
              // don't spin up the radio while the screen is off.
              pendingNetworkRefresh = true
            }
          } else {
            hasSeenNetwork = true
          }
        }
        override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) {
          updateNetworkFromCaps(networkCapabilities)
          pushDeviceStatus()
        }
        override fun onLost(network: Network) {
          updateNetworkFromCaps(cm.getNetworkCapabilities(cm.activeNetwork))
          pushDeviceStatus()
        }
      }
      networkCallback = cb
      cm.registerNetworkCallback(req, cb)
    } catch (_: Exception) { }
  }

  override fun onCreate(state: Bundle?) {
    // Direct .HomeLauncher alias: when transitioning between ACTIVITY_TYPE_STANDARD and
    // ACTIVITY_TYPE_HOME (e.g. the one-time moment the user grants ROLE_HOME while RipleyOS
    // is open as a normal app), AOSP instantiates a second MainActivity in the new root task
    // while Wry's single ProcessLifecycleOwner-backed RustWebView stays bound to the first.
    // Remove the superseded task and cleanly restart the process into the new root task so
    // MainActivity owns the single live RustWebView natively inside ACTIVITY_TYPE_HOME.
    val prior = currentRef?.get()
    if (webViewCreatedProcessWide && (prior == null || prior !== this)) {
      pendingProcessHandoff = true
      super.onCreate(state)
      val isHomeIntent = intent?.action == Intent.ACTION_MAIN &&
        intent?.hasCategory(Intent.CATEGORY_HOME) == true
      try { prior?.finishAndRemoveTask() } catch (_: Exception) { }
      if (!isHomeIntent) {
        val relaunch = Intent(intent).apply {
          addFlags(
            Intent.FLAG_ACTIVITY_NEW_TASK or
              Intent.FLAG_ACTIVITY_CLEAR_TASK or
              Intent.FLAG_ACTIVITY_NO_ANIMATION
          )
        }
        try { startActivity(relaunch) } catch (_: Exception) { }
        finish()
      }
      if (Build.VERSION.SDK_INT >= 34) {
        overrideActivityTransition(OVERRIDE_TRANSITION_OPEN, 0, 0)
        overrideActivityTransition(OVERRIDE_TRANSITION_CLOSE, 0, 0)
      } else {
        @Suppress("DEPRECATION")
        overridePendingTransition(0, 0)
      }
      // Post past initial onResume so ActivityTaskManager sees this HOME activity as active
      // rather than crashing during onCreate (which would trigger fallback to the prior launcher).
      window.decorView.postDelayed({
        android.os.Process.killProcess(android.os.Process.myPid())
      }, 120)
      return
    }
    currentRef = java.lang.ref.WeakReference(this)
    // Capture cold-start SOLO shortcut / deep link BEFORE Tauri setup creates the WebView.
    handleLaunchIntent(intent, coldStart = true)
    super.onCreate(state)
    LauncherIcons.applyTaskDescription(this)
    // Restore last known bar preferences immediately so cold starts and Activity recreations
    // never flash a duplicate Android status bar or wrong-contrast (white-on-light) system icons.
    val defaultLightBars =
      (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) != Configuration.UI_MODE_NIGHT_YES
    try {
      val uiPrefs = getSharedPreferences(UI_BARS_PREFS, Context.MODE_PRIVATE)
      immersiveStatusBar = uiPrefs.getBoolean(PREF_IMMERSIVE_BAR, true)
      lightSystemBars = uiPrefs.getBoolean(PREF_LIGHT_BARS, defaultLightBars)
      lockScreenTakeover = uiPrefs.getBoolean(PREF_LOCK_TAKEOVER, false)
      relyOnAndroidLock = uiPrefs.getBoolean(PREF_RELY_ANDROID_LOCK, true)
    } catch (_: Exception) {
      immersiveStatusBar = true
      lightSystemBars = defaultLightBars
      lockScreenTakeover = false
      relyOnAndroidLock = true
    }
    applyLockScreenTakeover()
    // Edge-to-edge: the WebView reaches the screen edges; system bar insets go to ROS as
    // --sa-*, while IME (soft keyboard) pads the root bottom so composers never hide behind the keyboard.
    WindowCompat.setDecorFitsSystemWindows(window, false)
    if (Build.VERSION.SDK_INT >= 30) {
      window.attributes = window.attributes.apply {
        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
      }
    } else if (Build.VERSION.SDK_INT >= 28) {
      window.attributes = window.attributes.apply {
        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
      }
    }
    if (Build.VERSION.SDK_INT < 35) {
      @Suppress("DEPRECATION")
      window.statusBarColor = Color.TRANSPARENT
      @Suppress("DEPRECATION")
      window.navigationBarColor = Color.TRANSPARENT
      if (Build.VERSION.SDK_INT >= 29) {
        @Suppress("DEPRECATION")
        window.isStatusBarContrastEnforced = false
      }
    }
    if (Build.VERSION.SDK_INT >= 29) {
      window.isNavigationBarContrastEnforced = false
    }
    applySystemBars()
    applyImmersiveStatusBar()
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { v, i ->
      val b = i.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      val ime = i.getInsets(WindowInsetsCompat.Type.ime())
      val imeBottom = ime.bottom
      if (v.paddingBottom != imeBottom) {
        v.setPadding(0, 0, 0, imeBottom)
      }
      val dc = i.displayCutout
      cutoutTop = dc?.safeInsetTop ?: 0
      cutoutCenterWidth = 0
      cutoutLeftPad = 0
      cutoutRightPad = 0
      if (dc != null) {
        val topRect = dc.boundingRects.firstOrNull { it.top < maxOf(cutoutTop, 120) && it.width() > 0 && it.height() > 0 }
        if (topRect != null) {
          val sw = resources.displayMetrics.widthPixels.coerceAtLeast(1)
          val d = resources.displayMetrics.density
          when {
            topRect.left < sw * 0.25f -> cutoutLeftPad = topRect.right
            topRect.right > sw * 0.75f -> cutoutRightPad = (sw - topRect.left).coerceAtLeast(0)
            else -> {
              // Symmetric clearance around screen center so the centered CSS grid cutout slot
              // completely protects punch-hole cameras with breathing room on both sides.
              val cx = sw / 2
              val halfClear = maxOf(cx - topRect.left, topRect.right - cx).coerceAtLeast(0)
              cutoutCenterWidth = halfClear * 2 + (14f * d).toInt()
            }
          }
        }
      }
      if (immersiveStatusBar) {
        val d = resources.displayMetrics.density
        val minBarPx = (36f * d).toInt()
        val baseTopbarPx = (28f * d).toInt()
        val barH = maxOf(minBarPx, cutoutTop)
        insetTop = (barH - baseTopbarPx).coerceAtLeast(0)
      } else {
        insetTop = b.top
      }
      insetBottom = if (imeBottom > 0) 0 else b.bottom
      insetLeft = b.left
      insetRight = b.right
      pushInsets()
      i
    }
    ViewCompat.requestApplyInsets(content)
    // The boot pump is started by onPageFinished (or its fallback) — not here — so its JS
    // pushes never contend with the first-screen parse.
    registerNetworkMonitor()
    registerScreenStateReceiver()
    registerForegroundMonitors()

    // Android Back / gesture back: embedded browser history first, then ROS shell
    // (overlays, sheets, windows, SOLO sub-routes/tabs, pager). False at root
    // backgrounds cleanly to Android Home (keeping Tor/wallet process warm).
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        handleRosSystemBack()
      }
    })

    // Android 13+ predictive back: with android:enableOnBackInvokedCallback="true" the system
    // routes gesture/back through OnBackInvokedDispatcher instead of onBackPressed(), so the
    // activity gets the platform predictive-back animation. Forward that callback into the very
    // same ROS back semantics; the OnBackPressedCallback above stays as the legacy path for
    // API < 33 and for when predictive back is switched off system-wide.
    if (Build.VERSION.SDK_INT >= 33) {
      val cb = OnBackInvokedCallback { handleRosSystemBack() }
      try {
        onBackInvokedDispatcher.registerOnBackInvokedCallback(
          OnBackInvokedDispatcher.PRIORITY_DEFAULT,
          cb
        )
        backInvokedCb = cb
      } catch (_: Exception) {
        // Defensive: if a platform/OEM refuses a second default-priority callback,
        // androidx.activity's OnBackPressedDispatcher bridge still forwards the event
        // to the OnBackPressedCallback above, so back behavior is unchanged.
      }
    }
  }

  /**
   * Single source of truth for Android back button / gesture back.
   * Returns to embedded browser history first, then delegates to the ROS shell
   * (__rosSystemBack('native') handles overlays, sheets, windows, SOLO sub-routes/tabs and the
   * pager). At the ROS root it backgrounds to Android Home with moveTaskToBack when RipleyOS is
   * not the default Home launcher, and does nothing (stays on Home) when it is.
   */
  private var lastBackUptimeMs = 0L

  private fun handleRosSystemBack() {
    val now = android.os.SystemClock.uptimeMillis()
    if (now - lastBackUptimeMs < 60L) return
    lastBackUptimeMs = now
    val xw = xappWeb
    if (xw != null && xw.visibility == View.VISIBLE && xw.canGoBack()) {
      xw.goBack()
      return
    }
    val child = embedWeb
    if (child != null && child.visibility == View.VISIBLE && child.canGoBack()) {
      child.goBack()
      return
    }
    val w = web
    val keepHome = isDefaultHomeLauncher()
    if (w == null) { if (!keepHome) moveTaskToBack(true); return }
    w.evaluateJavascript(
      "(function(){try{return !!(window.__rosSystemBack&&window.__rosSystemBack('native'));}catch(e){return false;}})()"
    ) { r -> if (r != "true" && !keepHome) moveTaskToBack(true) }
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    handleLaunchIntent(intent, coldStart = false)
  }

  override fun onDestroy() {
    NativeIoPlugin.cancelActiveBiometric()
    if (currentRef?.get() === this) {
      currentRef = null
    }
    handler.removeCallbacksAndMessages(null)
    pendingCameraRequest?.deny()
    pendingCameraRequest = null
    shareIoExecutor.shutdownNow()
    embedClose()
    xappClose()
    web = null
    networkCallback?.let { cb ->
      try {
        (getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager)?.unregisterNetworkCallback(cb)
      } catch (_: Exception) { }
    }
    networkCallback = null
    unregisterForegroundMonitors()
    unlockReceiver?.let { rx ->
      try { unregisterReceiver(rx) } catch (_: Exception) { }
    }
    unlockReceiver = null
    handler.removeCallbacks(reapplyImmersiveRunnable)
    if (Build.VERSION.SDK_INT >= 33) {
      backInvokedCb?.let { cb ->
        try { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(cb) } catch (_: Exception) { }
      }
    }
    backInvokedCb = null
    super.onDestroy()
  }

  override fun onWindowFocusChanged(hasFocus: Boolean) {
    super.onWindowFocusChanged(hasFocus)
    if (hasFocus) {
      resumeMainWebView()
      applySystemBars()
      if (immersiveStatusBar) {
        scheduleImmersiveReapply()
      }
    }
  }

  override fun onStart() {
    super.onStart()
    if (pendingProcessHandoff) return
    // Hide the system status bar and sync surface color in onStart() (before onResume) so
    // swipe-up-to-Home transitions from other apps don't flash Android's status bar over ROS.
    applySystemBars()
    if (immersiveStatusBar) {
      applyImmersiveStatusBar()
    }
    registerForegroundMonitors()
    resumeMainWebView()
  }

  override fun onResume() {
    super.onResume()
    if (pendingProcessHandoff) return
    isForeground = true
    currentRef = java.lang.ref.WeakReference(this)
    suppressNextAutoLock = false
    finalizePendingHomeDisable()
    applyLockScreenTakeover()
    registerForegroundMonitors()
    applySystemBars()
    if (immersiveStatusBar) {
      applyImmersiveStatusBar()
    }
    LauncherIcons.applyTaskDescription(this, NativeIoPlugin.activeOrPendingIcon(this))
    resumeMainWebView()
    embedTabs.values.forEach { it.onResume() }
    xappWeb?.onResume()
    // Re-invalidate once after Android's Keyguard dismiss transition finishes so
    // Chromium re-composites all live WebView tiles instead of leaving fixed app layers blank.
    handler.postDelayed({
      if (isForeground && !isDestroyed && !isFinishing) {
        resumeMainWebView()
      }
    }, 120)
    nativeSetDormant(false)
    if (pendingNetworkRefresh) {
      pendingNetworkRefresh = false
      nativeNetworkChanged()
    }
    pushInsets()
    pushDeviceStatus(force = true)
    nativeResume()
  }
  override fun onPause() {
    if (pendingProcessHandoff) {
      super.onPause()
      return
    }
    isForeground = false
    handler.removeCallbacks(pump)
    handler.removeCallbacks(reapplyImmersiveRunnable)
    embedTabs.values.forEach { it.onPause() }
    xappWeb?.onPause()
    nativeLock()
    // WryActivity.onPause() pauses mWebView; mirror that in `webPaused`.
    webPaused = true
    super.onPause()
  }
  override fun onStop() {
    if (pendingProcessHandoff) {
      super.onStop()
      return
    }
    isForeground = false
    NativeIoPlugin.cancelActiveBiometric()
    unregisterForegroundMonitors()
    if (!isChangingConfigurations) {
      // WryActivity.onPause() already pauses mWebView; reserve extra pauseMainWebView() for
      // ACTION_SCREEN_OFF so brief local-app switches don't double-pause the compositor.
      nativeSetDormant(true)
    }
    val skipAppSwitchLock = isDefaultHomeLauncher() && relyOnAndroidLock && !lockScreenTakeover && isScreenInteractive()
    if (!suppressNextAutoLock && !isChangingConfigurations && !skipAppSwitchLock) {
      nativeBackgroundLock()
    }
    if (!isChangingConfigurations) {
      NativeIoPlugin.flushPendingAppIcon(this)
    }
    super.onStop()
  }
}
