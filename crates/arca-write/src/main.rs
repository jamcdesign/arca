//! arca-write empty-checkpoint <image>
//!
//! Writes one empty transaction to a disk image file. For testing the writer
//! against Apple's own checker; it refuses real disks.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["empty-checkpoint", image] => match arca_write::empty_checkpoint_on_image(Path::new(image)) {
            Ok(xid) => {
                println!("committed transaction {xid}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("arca-write: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: arca-write empty-checkpoint <image>");
            ExitCode::FAILURE
        }
    }
}
