//! A test tool that works only from its own tree, like Zig. It exits 3
//! unless `data.txt` is beside its executable. Then it prints each argument
//! on its own line. When the first is `spawn` it starts a copy of itself
//! with `wait`. When the first is either, it waits for standard input to
//! close. Then it exits 7.

use std::{env, io, path::PathBuf, process};

fn main() {
    let beside = env::current_exe().map(|exe| exe.with_file_name("data.txt"));
    if !beside.is_ok_and(|data: PathBuf| data.is_file()) {
        eprintln!("probe: no data.txt beside the executable");
        process::exit(3);
    }
    let arguments: Vec<String> = env::args().skip(1).collect();
    for argument in &arguments {
        println!("{argument}");
    }
    let mode = arguments.first().map(String::as_str);
    if mode == Some("spawn") {
        let _ = process::Command::new(env::current_exe().unwrap())
            .arg("wait")
            .spawn();
    }
    if matches!(mode, Some("wait" | "spawn")) {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
    }
    process::exit(7);
}
