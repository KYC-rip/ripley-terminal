package run.ripley.terminal

import android.app.Notification
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import org.json.JSONArray
import org.json.JSONObject

/**
 * Read-only bridge between Android's notification stream and the RipleyOS in-shell
 * notification centre.
 *
 * RipleyOS draws its own status bar and notification shade, so third-party app
 * notifications never reach the user. This listener keeps a snapshot of the
 * *active* StatusBarNotifications so `NativeIoPlugin.listDeviceNotifications`
 * can hand them to the web UI (which merges them into its bell panel) and so the
 * launcher can render per-icon dots. Dismissing a row delegates back to
 * `cancelNotification`, which is the same action as swiping the notification
 * away in the system shade.
 *
 * Nothing is persisted, logged, or sent off-device: only the title/text the OS
 * already displays on the lock screen is exposed, and only to the bundled
 * ros-android webview (the Rust command wrapper calls require_local()).
 */
class RosNotificationListener : NotificationListenerService() {

  companion object {
    @Volatile private var instance: RosNotificationListener? = null
    @Volatile private var connected: Boolean = false

    /** The live service instance, or null when the user has not granted notification access. */
    fun current(): RosNotificationListener? = instance

    fun isConnected(): Boolean = connected

    /** ComponentName of this listener, e.g. run.ripley.terminal/run.ripley.terminal.RosNotificationListener. */
    fun component(context: Context): ComponentName =
      ComponentName(context, RosNotificationListener::class.java)

    /** True when the user has enabled this listener in Settings → Notification access. */
    fun isAccessGranted(context: Context): Boolean {
      return try {
        val flat = Settings.Secure.getString(context.contentResolver, "enabled_notification_listeners") ?: return false
        val self = component(context)
        flat.split(":").any { entry ->
          val cn = ComponentName.unflattenFromString(entry.trim()) ?: return@any false
          cn.packageName == self.packageName && cn.className == self.className
        }
      } catch (_: Exception) {
        false
      }
    }

    /** Open the system notification-access screen so the user can grant it (no adb needed). */
    fun openAccessSettings(context: Context) {
      val intent = Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
      try {
        context.startActivity(intent)
      } catch (_: Exception) {
        context.startActivity(Intent(Settings.ACTION_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
      }
    }
  }

  override fun onListenerConnected() {
    instance = this
    connected = true
  }

  override fun onListenerDisconnected() {
    connected = false
  }

  override fun onDestroy() {
    if (instance === this) instance = null
    connected = false
    super.onDestroy()
  }

  private fun charExtra(n: Notification, key: String): String? =
    try {
      n.extras.getCharSequence(key)?.toString()?.trim()?.takeIf { it.isNotEmpty() }
    } catch (_: Exception) {
      null
    }

  private fun titleOf(n: Notification): String? =
    charExtra(n, Notification.EXTRA_TITLE)
      ?: charExtra(n, Notification.EXTRA_TITLE_BIG)
      ?: n.tickerText?.toString()?.trim()?.takeIf { it.isNotEmpty() }

  private fun textOf(n: Notification): String? =
    charExtra(n, Notification.EXTRA_BIG_TEXT)
      ?: charExtra(n, Notification.EXTRA_TEXT)
      ?: charExtra(n, Notification.EXTRA_SUB_TEXT)
      ?: charExtra(n, Notification.EXTRA_SUMMARY_TEXT)

  /**
   * Channel display name for a notification, used as a last-resort text fallback.
   * Notifications built from a custom RemoteViews (e.g. DeskClock's timer) often
   * carry android.title=null / android.text=null because the real content lives in
   * the remote view; without a fallback they would be dropped and their app icon
   * would never get a dot.
   */
  private fun channelOf(pkg: String, channelId: String?): String? {
    if (channelId.isNullOrEmpty()) return null
    return try {
      val mgr = getSystemService(android.app.NotificationManager::class.java) ?: return null
      mgr.getNotificationChannel(pkg, channelId)?.name?.toString()?.trim()?.takeIf { it.isNotEmpty() }
    } catch (_: Exception) {
      null
    }
  }

  private val labelCache = HashMap<String, String>()

  private fun labelOf(pkg: String): String {
    labelCache[pkg]?.let { return it }
    val label = try {
      val pm = packageManager
      val ai = pm.getApplicationInfo(pkg, 0)
      pm.getApplicationLabel(ai).toString().trim().ifEmpty { pkg }
    } catch (_: Exception) {
      pkg
    }
    if (labelCache.size > 200) labelCache.clear()
    labelCache[pkg] = label
    return label
  }

  /** Active notifications as a JSON array, newest first. Safe to call from the plugin's IO thread. */
  fun snapshotJson(): JSONArray {
    val out = JSONArray()
    val items: Array<StatusBarNotification> = try {
      activeNotifications ?: return out
    } catch (_: Exception) {
      return out
    }
    val self = packageName
    for (sbn in items) {
      try {
        val n = sbn.notification ?: continue
        val pkg = sbn.packageName ?: continue
        if (pkg == self) continue
        val appLabel = labelOf(pkg)
        var title = titleOf(n)
        var text = textOf(n)
        // Notifications built from a custom RemoteViews (e.g. DeskClock's timer,
        // media/ongoing notifications) expose android.title=null and android.text=null
        // even though the system shade shows them. Rather than dropping them, fall
        // back to package/channel attribution so the app icon still gets a dot and
        // the bell still lists the row.
        if (title == null && text == null) {
          val channel = channelOf(pkg, n.channelId)
          title = appLabel
          text = channel ?: n.category?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: ""
        }
        out.put(
          JSONObject()
            .put("key", sbn.key ?: "$pkg/${sbn.id}")
            .put("packageName", pkg)
            .put("appLabel", appLabel)
            .put("title", title ?: "")
            .put("text", text ?: "")
            .put("postTime", sbn.postTime)
            .put("hasContentIntent", n.contentIntent != null)
            .put("clearable", sbn.isClearable)
            .put("ongoing", sbn.isOngoing)
            .put("category", n.category ?: "")
            .put("groupKey", sbn.groupKey ?: "")
        )
      } catch (_: Exception) {
        // A malformed or racing notification must never take down the listener.
      }
    }
    // Newest first; the web layer re-sorts merged lists anyway.
    return out
  }

  /** Cancel (dismiss) one notification by its StatusBarNotification key. */
  fun cancelByKey(key: String): Boolean {
    return try {
      cancelNotification(key)
      true
    } catch (_: Exception) {
      false
    }
  }
}
