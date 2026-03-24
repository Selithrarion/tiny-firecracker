use anyhow::{Context, Result};
use clap::Parser;
use nix::unistd::{Gid, Uid};
use std::path::PathBuf;
use tiny_firecracker::jailer::JailerConfig;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(long)]
    id: String,

    #[arg(long)]
    exec_file: PathBuf,

    #[arg(long)]
    uid: u32,

    #[arg(long)]
    gid: u32,

    #[arg(last = true)]
    exec_args: Vec<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let config = JailerConfig {
        id: args.id,
        exec_file: args.exec_file,
        uid: Uid::from_raw(args.uid),
        gid: Gid::from_raw(args.gid),
        chroot_base_dir: PathBuf::from("/tmp/jails"),
        exec_args: args.exec_args,
    };

    config.run().context("failed to run jailer")?;

    Ok(())
}
