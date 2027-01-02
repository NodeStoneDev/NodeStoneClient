//! `nodestone` — command-line client for NodeStone.
//!
//! Downloads Minecraft (and any other Nodestone namespace) through the verified
//! manifest and aggregated web seeds, seeds the result over BitTorrent v2, and can
//! run as a long-lived seeder daemon that keeps the latest version seeded.

mod bus;
mod cli;
mod commands;
mod daemon;
mod dclient;
mod download;
mod logging;
mod matrix;
mod output;
mod proto;
mod providers;
mod settings;
mod state;
mod tui;

fn main() {
    let exit = cli::run();
    std::process::exit(exit);
}
