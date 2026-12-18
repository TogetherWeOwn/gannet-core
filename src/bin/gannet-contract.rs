use std::path::PathBuf;

use gannet_core::client::{TARBALL, tarball};
use gannet_core::contract::{CONTRACT_DIR, PACKAGE_DIR, generate, package_tree, read_tree, repo};

/// `gannet-contract` rewrites the generated contract and package in the repository.
/// `gannet-contract pack <dir>` writes the package tarball into `<dir>`.
fn main() -> std::io::Result<()> {
    let files = generate();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, dir] = args.as_slice()
        && command == "pack"
    {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(TARBALL);
        std::fs::write(&target, tarball(&package_tree(&files)))?;
        println!("wrote {}", target.display());
        return Ok(());
    }
    assert!(args.is_empty(), "usage: gannet-contract [pack <dir>]");

    for dir in [CONTRACT_DIR, PACKAGE_DIR] {
        for stale in read_tree(&repo().join(dir))?
            .keys()
            .map(|p| format!("{dir}/{p}"))
            .filter(|p| !files.contains_key(p))
        {
            std::fs::remove_file(repo().join(stale))?;
        }
    }
    for (path, bytes) in &files {
        let target = repo().join(path);
        std::fs::create_dir_all(target.parent().expect("files live under the repository"))?;
        std::fs::write(target, bytes)?;
    }
    println!("wrote {} files", files.len());
    Ok(())
}
