use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-changed=proto");
    // No client: the project serves its services and calls nothing.
    ulo_build::configure()
        .build_client(false)
        .compile(&protos(Path::new("proto"))?, &["proto"])?;
    Ok(())
}

/// Every `.proto` under `dir`, so a new file is compiled with no edit here.
fn protos(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(protos(&path)?);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "proto")
        {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}
