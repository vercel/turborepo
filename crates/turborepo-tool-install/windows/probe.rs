//! A test tool that works only from its own tree, like Zig. It exits 3
//! unless `data.txt` is beside its executable. Then it prints each argument
//! on its own line, waits for standard input to close when the first is
//! `wait`, and exits 7.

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
    if arguments.first().is_some_and(|first| first == "wait") {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
    }
    process::exit(7);
}
