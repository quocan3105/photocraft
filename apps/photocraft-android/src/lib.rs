//! PhotoCraft for the Galaxy Tab S8: the desktop app's own interface and engine in a native ARM64 APK, drawn with
//! Vulkan. `android/` holds the Gradle project and its one Java class, `MainActivity`.
//!
//! What a tablet needs beside the desktop app lives here: the system document picker as the file service (`bridge`),
//! mouse, S Pen and keyboard input winit does not forward on Android (`input`), and a small bar in the corner with Open,
//! the viewport lock, the interface size and a frame counter (`shell`).

#[cfg(any(target_os = "android", test))]
mod bridge;
#[cfg(any(target_os = "android", test))]
mod input;
#[cfg(target_os = "android")]
mod services;
#[cfg(target_os = "android")]
mod shell;
#[cfg(any(target_os = "android", test))]
mod viewport_lock;

/// Where Android starts the app: GameActivity's native side calls it on a thread of its own once `MainActivity` is
/// created. `AndroidApp` is one pointer, passed the same way under the C and the Rust calling convention.
#[cfg(target_os = "android")]
#[allow(improper_ctypes_definitions, reason = "android-activity, the one caller, is Rust")]
#[unsafe(no_mangle)]
pub extern "C" fn android_main(app: android_activity::AndroidApp) {
    shell::run(app);
}
