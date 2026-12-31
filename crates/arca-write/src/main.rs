//! arca-write <empty-checkpoint|release> <image>
//!
//! Writes one transaction to a disk image file. For testing the writer against
//! Apple's own checker; it refuses real disks.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["empty-checkpoint", image] => arca_write::commit_on_image(Path::new(image), arca_write::plan_empty_checkpoint),
        ["release", image] => arca_write::commit_on_image(Path::new(image), arca_write::plan_release),
        _ => {
            eprintln!("usage: arca-write <empty-checkpoint|release> <image>");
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