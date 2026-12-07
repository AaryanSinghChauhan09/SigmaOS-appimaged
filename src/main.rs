//! appimaged — integrate AppImages into the SigmaOS desktop.
//!
//! Usage:
//!   appimaged integrate <file.AppImage>   Integrate one AppImage
//!   appimaged integrate-dir <dir>         Integrate every AppImage in dir
//!   appimaged unintegrate <slug|path>     Remove an integrated app
//!   appimaged list                        List integrated apps
//!   appimaged watch <dir> [--interval S]  Daemon: integrate new/updated files
//!
//! State: $SIGMAOS_APPMAGED_DIR or
//! $XDG_DATA_HOME/sigmaos-appimaged (default ~/.local/share/sigmaos-appimaged).
//! Desktop entries land in $XDG_DATA_HOME/applications/appimage-<slug>.desktop.

use sigmaos_appimaged::appimage;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

fn usage() -> ! {
    eprintln!("usage: appimaged integrate <file> | integrate-dir <dir> | unintegrate <slug|path> | list | watch <dir> [--interval SECS]");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };

    match cmd.as_str() {
        "integrate" => {
            let Some(f) = args.get(1) else { usage() };
            match appimage::integrate(Path::new(f)) {
                Ok(rec) => {
                    println!(
                        "integrated {} -> {}",
                        rec.appimage.display(),
                        rec.desktop_file.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("appimaged: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "integrate-dir" => {
            let Some(d) = args.get(1) else { usage() };
            match appimage::integrate_dir(Path::new(d)) {
                Ok(results) => {
                    let mut fail = false;
                    for (p, res) in results {
                        match res {
                            Ok(rec) => println!(
                                "integrated {} -> {}",
                                p.display(),
                                rec.desktop_file.display()
                            ),
                            Err(e) => {
                                eprintln!("appimaged: {}: {e}", p.display());
                                fail = true;
                            }
                        }
                    }
                    if fail {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(e) => {
                    eprintln!("appimaged: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "unintegrate" => {
            let Some(key) = args.get(1) else { usage() };
            match appimage::unintegrate(key) {
                Ok(true) => {
                    println!("removed {key}");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("appimaged: no integrated app matches {key}");
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("appimaged: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "list" => {
            for e in appimage::list_integrated() {
                println!(
                    "{}\t{}\t{}",
                    e.slug,
                    e.appimage.display(),
                    e.desktop_file.display()
                );
            }
            ExitCode::SUCCESS
        }
        "watch" => {
            let Some(d) = args.get(1) else { usage() };
            let interval = args
                .iter()
                .position(|a| a == "--interval")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(5);
            appimage::watch(Path::new(d), Duration::from_secs(interval));
        }
        _ => usage(),
    }
}
