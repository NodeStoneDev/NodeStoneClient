//! `nodestone` — command-line client for NodeStone.
//!
//! Downloads Minecraft (and any other Nodestone namespace) through the verified
//! manifest and aggregated web seeds, seeds the result over BitTorrent v2, and can
//! run as a long-lived seeder daemon that keeps the latest version seeded.

mod cli;
mod commands;
mod logging;
mod matrix;
mod output;
mod providers;
mod state;
mod tui;

fn main() {
    let exit = cli::run();
    std::process::exit(exit);
}
