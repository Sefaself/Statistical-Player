//! Core domain logic: settings, commands, state machine, and snapshot types.

mod media_publisher;
pub mod play_counter;
pub mod player;
pub mod session;
pub mod settings;
pub mod types;

pub use play_counter::{PlayCounter, PlayRecord};
pub use player::{PlayerCore, PlayerHandle};
pub use session::Session;
pub use settings::{Settings, ThemeSetting};
pub use types::{
    MediaPlaybackState, MediaTrackMetadata, MediaUpdate, PlaybackState, PlayerCommand,
    PlayerSnapshot, RepeatMode, TrackItem,
};
