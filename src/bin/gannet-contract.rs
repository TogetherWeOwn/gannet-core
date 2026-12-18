use std::path::{Path, PathBuf};

use gannet_core::contract::{generate, read_tree};

fn main() -> std::io::Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/v1"));
    let files = generate();
    for stale in read_tree(&dir)?
        .keys()
        .filter(|p| !files.iter().any(|(f, _)| f == *p))
    {
        std::fs::remove_file(dir.join(stale))?;
    }
    for (path, bytes) in &files {
        let target = dir.join(path);
        std::fs::create_dir_all(target.parent().expect("files live under the contract dir"))?;
        std::fs::write(target, bytes)?;
    }
    println!("wrote {} files to {}", files.len(), dir.display());
    Ok(())
}
