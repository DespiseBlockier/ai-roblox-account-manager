//! ram-release package <version> <exe> <repo root> <out dir>
//! ram-release sign <publisher.dpapi> <release.zip> <manifest.json> <manifest.sig> <version>

use std::path::Path;

fn notices(repo: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let folder = repo.join("rust").join("third-party");
    if let Ok(entries) = std::fs::read_dir(&folder) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".txt") {
                if let Ok(bytes) = std::fs::read(e.path()) {
                    out.push((name, bytes));
                }
            }
        }
    }
    out
}

fn run(args: &[String]) -> Result<(), ram_release::Error> {
    match args {
        [cmd, version, exe, repo, out] if cmd == "package" => {
            let repo = Path::new(repo);
            let zip = ram_release::package(
                &ram_release::Package {
                    version,
                    exe: Path::new(exe),
                    readme: &repo.join("README.md"),
                    license: &repo.join("LICENSE"),
                    notice: &repo.join("NOTICE.md"),
                    example: &repo.join("examples").join("join-group.js"),
                    notices: notices(repo),
                },
                Path::new(out),
            )?;
            println!("Shareable ZIP: {}", zip.display());
            Ok(())
        }
        [cmd, key, zip, manifest, sig, version] if cmd == "sign" => {
            #[cfg(windows)]
            {
                let protected = std::fs::read(key)?;
                let secret = ram_core::platform::dpapi_unprotect(&protected, ram_release::SIGNING_ENTROPY)?;
                ram_release::sign(&secret, Path::new(zip), version, Path::new(manifest), Path::new(sig))?;
                println!("Signed release manifest. No private key or account data was included.");
                Ok(())
            }
            #[cfg(not(windows))]
            {
                let _ = (key, zip, manifest, sig, version);
                Err("Signing uses the Windows-user-protected publisher key and only runs on Windows.".into())
            }
        }
        _ => Err("Usage: ram-release package <version> <exe> <repo root> <out dir> | sign <publisher.dpapi> <release.zip> <manifest.json> <manifest.sig> <version>".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
