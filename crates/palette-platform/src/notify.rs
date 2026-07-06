//! Desktop notifications via the freedesktop `org.freedesktop.Notifications`
//! DBus interface (implemented by Plasma, GNOME Shell, dunst, mako, …).
//!
//! One fire-and-forget call: normal urgency, alarm icon, 10 s expiry. Errors
//! are stringly-typed on purpose — callers (the timers provider's notifier
//! closure) only ever log them.

use std::collections::HashMap;

use zbus::zvariant::Value;

/// Post a transient desktop notification.
pub async fn notify(summary: &str, body: &str) -> Result<(), String> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|e| format!("session bus unavailable: {e}"))?;
    let hints: HashMap<&str, Value> = HashMap::from([("urgency", Value::U8(1))]);
    connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "palette",        // app_name
                0u32,             // replaces_id: never replace
                "alarm-symbolic", // app_icon
                summary,
                body,
                Vec::<&str>::new(), // actions: none
                hints,
                10_000i32, // expire_timeout (ms)
            ),
        )
        .await
        .map_err(|e| format!("no notification daemon answered: {e}"))?;
    Ok(())
}
