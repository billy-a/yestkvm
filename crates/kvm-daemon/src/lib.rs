mod app_badge;
pub mod clipboard;
pub mod clipboard_files;
#[cfg(target_os = "windows")]
mod clipboard_virtual;
pub mod coordinator;
pub mod device_link;
pub mod file_link;
mod held_up;
pub mod log_file;

pub mod p2p;
mod peers;
pub mod runtime;
mod window_moves;
pub mod window_sync;

#[cfg(target_os = "windows")]
pub use clipboard::WindowsClipboardProvider;
pub use clipboard::{
    CLIPBOARD_CHUNK_SIZE, ClipboardPayload, ClipboardProvider, ClipboardSyncEngine,
    MAX_CLIPBOARD_BYTES, MIME_IMAGE_PNG, MIME_TEXT_PLAIN, MockClipboardProvider,
};
pub use coordinator::SessionCoordinator;
pub use window_sync::{UnifiedSwitcherEngine, encode_icon_blob, encode_thumbnail_blob};
