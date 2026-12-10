//! Whether the settings app's sidebar shows only icons, stored in
//! `[settings_app]` of `config.toml` (migrated from legacy `settings-app.txt`).

use std::io;

/// True when the sidebar was last left showing only icons.
pub fn load_compact() -> bool {
    sweet_engine::paths::load_sidebar_compact()
}

pub fn save_compact(compact: bool) -> io::Result<()> {
    sweet_engine::paths::save_sidebar_compact(compact)
}
