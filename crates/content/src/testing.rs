//! Locates the real `0000_core` content pack for tests in this workspace.

use std::path::PathBuf;

/// `$VPET_CORE_DIR`, or a usual install location. Returns `None` (and says so) when the pack
/// is not installed, but panics if `$VPET_CORE_DIR` is set and wrong, so CI cannot skip silently.
#[must_use]
pub fn core_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("VPET_CORE_DIR").filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        assert!(
            dir.join("info.lps").is_file(),
            "VPET_CORE_DIR=`{}` is not a VPet 0000_core folder",
            dir.display()
        );
        return Some(dir);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map_or_else(|| home.join(".local/share"), PathBuf::from);
    let found = [
        data.join("vpet-rs/content/0000_core"),
        home.join("Documents/VPet/VPet-Simulator.Windows/mod/0000_core"),
    ]
    .into_iter()
    .find(|dir| dir.join("info.lps").is_file());
    if found.is_none() {
        eprintln!("skipped: VPet 0000_core not found (set VPET_CORE_DIR to run this test)");
    }
    found
}
