package run.ripley.terminal

import android.app.Activity
import android.content.Intent
import android.os.Build
import android.os.Bundle

/**
 * Lightweight Android Home launcher trampoline.
 *
 * Tauri/Wry creates a single RustWebView per process via ProcessLifecycleOwner, so hosting
 * CATEGORY_HOME directly on MainActivity (or an activity-alias to MainActivity) causes AOSP
 * to spawn a second MainActivity instance with an empty content view whenever MainActivity
 * already exists in a STANDARD task (e.g. immediately upon granting ROLE_HOME, or on deep
 * links / launcher icon taps). Routing CATEGORY_HOME through this translucent trampoline keeps
 * MainActivity strictly single-instance in one task across every entry point.
 */
class HomeLauncher : Activity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    forwardToMain()
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    forwardToMain()
  }

  private fun forwardToMain() {
    val main = Intent(this, MainActivity::class.java).apply {
      action = Intent.ACTION_MAIN
      addFlags(
        Intent.FLAG_ACTIVITY_NEW_TASK or
          Intent.FLAG_ACTIVITY_SINGLE_TOP or
          Intent.FLAG_ACTIVITY_REORDER_TO_FRONT or
          Intent.FLAG_ACTIVITY_NO_ANIMATION
      )
      putExtra(MainActivity.EXTRA_HOME_LAUNCH, true)
    }
    try {
      startActivity(main)
    } catch (_: Exception) { }
    finish()
    if (Build.VERSION.SDK_INT >= 34) {
      overrideActivityTransition(OVERRIDE_TRANSITION_OPEN, 0, 0)
      overrideActivityTransition(OVERRIDE_TRANSITION_CLOSE, 0, 0)
    } else {
      @Suppress("DEPRECATION")
      overridePendingTransition(0, 0)
    }
  }
}
