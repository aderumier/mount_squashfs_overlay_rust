//! Conversion of RetroBat-style `.deletions` files to whiteouts
//! (port of `migrate.go`).

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::Path;

/// Converts `<overlay>/.deletions` (one deleted path per line, backslash
/// separated, e.g. `\subdir\file.rom`) into zero-byte `.wh.<name>` files,
/// then removes the `.deletions` file. Missing file is not an error.
pub fn migrate_deletions(overlay_dir: &Path) -> io::Result<()> {
    let deletions = overlay_dir.join(".deletions");
    let f = match File::open(&deletions) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for line in BufReader::new(f).lines() {
        let line = line?;
        let p = line.trim().replace('\\', "/");
        let comps: Vec<&str> = p.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        let Some((name, parent)) = comps.split_last() else { continue };
        let mut dir = overlay_dir.to_path_buf();
        for c in parent {
            dir.push(c);
        }
        fs::create_dir_all(&dir)?;
        File::create(dir.join(format!(".wh.{name}")))?;
    }
    fs::remove_file(deletions)
}
