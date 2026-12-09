//! sweet-ime conversion engine.

#[cfg(any(windows, target_os = "android", target_os = "linux"))]
pub mod alpha_feedback;
pub mod app_modes;
pub mod cancel;
pub mod converter;
pub mod dict;
pub mod english;
pub mod external_dict;
pub mod keymap;
pub mod learning;
pub mod live;
pub mod net;
pub mod number;
pub mod paths;
pub mod reports;
pub mod romaji;
mod word_keys;
pub mod session;
pub mod simeji;
pub mod special;
pub mod system_load;
pub mod text_file;
pub mod theme;
pub mod theme_bundle;
pub mod trust;
pub mod typo;
pub mod user_dict;
pub mod user_file;
pub mod width;

pub use converter::{Conversion, Converter, ConverterApi, FastDecision, Reranker, Segment, Word};
pub use dict::Dictionary;
pub use keymap::{Keymap, KeymapPreset};
pub use learning::UserHistory;
pub use user_dict::UserDictionary;
pub use theme::{Theme, UserTheme};
pub use session::{
    AnimationSpeed, CandidateFontWeight, CandidateList, CandidateNumberLabelStyle, KanaForm,
    Key, ListKind, Options, Preedit, PunctuationStyle, ReadingColor, Session, SpanAttr,
};
