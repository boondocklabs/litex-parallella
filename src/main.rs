mod bench;
mod board;
mod program;

use clap::{Parser, Subcommand};
use std::{error::Error, path::PathBuf};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(version, about = "Control the LiteX Parallella from Linux")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect the link, control reset, or test core SRAM.
    Control {
        #[command(subcommand)]
        action: Control,
    },
    /// Verify and measure eLink transfers.
    #[command(visible_alias = "benchmark")]
    Bench {
        #[arg(value_enum)]
        mode: bench::Mode,
        #[arg(long, default_value = "9", value_parser = clap::value_parser!(u32).range(1..))]
        rounds: u32,
    },
    /// Load a freestanding Epiphany ELF into local SRAM and signal SYNC.
    Run {
        image: PathBuf,
        /// Physical core ID, in hexadecimal.
        #[arg(long, default_value = "0x808", value_parser = core_id)]
        core: u32,
    },
}

#[derive(Subcommand)]
enum Control {
    Status,
    Enable,
    Disable,
    Reset,
    Test,
}

fn core_id(value: &str) -> std::result::Result<u32, String> {
    let id = u32::from_str_radix(value.strip_prefix("0x").unwrap_or(value), 16)
        .map_err(|_| "expected a hexadecimal core ID")?;
    if (32..36).contains(&(id >> 6)) && (8..12).contains(&(id & 63)) {
        Ok(id)
    } else {
        Err("expected a core on the E16 mesh (rows 32–35, columns 8–11)".into())
    }
}

fn execute(command: Command) -> Result {
    let board = board::Board::open()?;
    match command {
        Command::Control {
            action: Control::Status,
        } => {
            println!(
                "link={:#x} diagnostics={:#x}",
                board.csr.read(2),
                board.csr.read(3)
            );
        }
        Command::Control {
            action: Control::Test,
        } => board.test_sram()?,
        Command::Control { action } => {
            let driver = board::driver()?;
            match action {
                Control::Enable => board::request(&driver, 8, &1u32)?,
                Control::Disable => board::request(&driver, 8, &0u32)?,
                Control::Reset => {
                    board::request(&driver, 8, &0u32)?;
                    board::request(&driver, 8, &1u32)?;
                }
                _ => unreachable!(),
            }
            println!("link={:#x}", board.csr.read(2));
        }
        Command::Bench { mode, rounds } => bench::run(&board, mode, rounds)?,
        Command::Run { image, core } => program::run(&board, &image, core)?,
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match execute(Cli::parse().command) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("parallella: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
