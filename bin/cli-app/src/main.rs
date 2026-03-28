//! Example CLI binary crate for this workspace template.

#![allow(clippy::print_stdout)]

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "cli-app", version, about = "CLI example for this workspace template")]
struct Args {
    #[arg(short, long, default_value = "world")]
    name: String,
}

fn main() {
    let args = Args::parse();
    println!("{}", common::greeting(&args.name));
}
