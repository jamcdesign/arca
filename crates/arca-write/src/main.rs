//! arca-write <command> <image> ...
//!
//! Changes a disk image file, one transaction per run. For testing the writer
//! against Apple's own checker; it refuses real disks.

mod stress;

use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use arca_write::{commit_on_image, plan_changes};

/// Splits "/a/b/c" into the folder "/a/b" and the name "c".
fn split(path: &str) -> (&str, &str) {
    let path = path.trim_end_matches('/');
    path.rsplit_once('/').unwrap_or(("", path))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["empty-checkpoint", image] => commit_on_image(Path::new(image), arca_write::plan_empty_checkpoint),
        ["release", image] => commit_on_image(Path::new(image), arca_write::plan_release),
        ["stress", image, seed, rounds, mirror] => {
            let run = stress::run(Path::new(image), seed.parse().unwrap_or(1), rounds.parse().unwrap_or(10), Path::new(mirror));
            return match run {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("arca-write: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        ["touch", image] => commit_on_image(Path::new(image), |c| plan_changes(c, now, |_| Ok(()))),
        ["mkdir", image, path] => commit_on_image(Path::new(image), |c| {
            plan_changes(c, now, |t| {
                let (dir, name) = split(path);
                let parent = t.resolve(dir)?;
                t.create(parent, name, None).map(|_| ())
            })
        }),
        ["put", image, path, local] => match std::fs::read(local) {
            Ok(data) => commit_on_image(Path::new(image), |c| {
                plan_changes(c, now, |t| {
                    let (dir, name) = split(path);
                    let parent = t.resolve(dir)?;
                    t.create(parent, name, Some(&data)).map(|_| ())
                })
            }),
            Err(e) => Err(e.into()),
        },
        ["rm", image, path] => commit_on_image(Path::new(image), |c| {
            plan_changes(c, now, |t| {
                let (dir, name) = split(path);
                let parent = t.resolve(dir)?;
                t.remove(parent, name)
            })
        }),
        ["mv", image, from, to] => commit_on_image(Path::new(image), |c| {
            plan_changes(c, now, |t| {
                let ((dir, name), (new_dir, new_name)) = (split(from), split(to));
                let (parent, new_parent) = (t.resolve(dir)?, t.resolve(new_dir)?);
                t.rename(parent, name, new_parent, new_name)
            })
        }),
        _ => {
            eprintln!("usage: arca-write <empty-checkpoint|release|touch> <image>\n       arca-write mkdir <image> <path>\n       arca-write put <image> <path> <local file>\n       arca-write rm <image> <path>\n       arca-write mv <image> <from> <to>");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(xid) => {
            println!("committed transaction {xid}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("arca-write: {e}");
            ExitCode::FAILURE
        }
    }
}