#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

fn main() {
    let mut it = std::env::args_os();
    let prog: OsString = it
        .next()
        .unwrap_or_else(|| OsString::from("dpkg-mergechangelogs"));
    let args: Vec<Vec<u8>> = it.map(|a| a.as_bytes().to_vec()).collect();
    let _ = prog;
    std::process::exit(sigmaos_dpkg_mergechangelogs::run(&args, prog.as_bytes()));
}
