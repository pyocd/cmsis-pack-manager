extern crate clap;

use anyhow::Error;
use clap::{Arg, ArgAction, Command};
use cmsis_cli::{
    check_args, check_command, dump_devices_args, dump_devices_command, install_args,
    install_command, update_args, update_command, Config,
};

fn main() {
    // Note: This argument parser should do nothing more than handle
    let mut app = Command::new("CMSIS Pack manager")
        .arg(
            Arg::new("verbose")
                .short('v')
                .action(ArgAction::SetTrue)
                .help("Sets the level of verbosity"),
        )
        .subcommand(update_args())
        .subcommand(check_args())
        .subcommand(dump_devices_args())
        .subcommand(install_args());
    let matches = app.get_matches_mut();

    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();
    log::debug!("Logging ready.");

    match matches.subcommand() {
        Some(("update", sub_m)) => {
            Config::new()
                .map_err(Error::from)
                .and_then(|config| update_command(&config, sub_m))
                .unwrap();
        }
        Some(("install", sub_m)) => {
            Config::new()
                .map_err(Error::from)
                .and_then(|config| install_command(&config, sub_m))
                .unwrap();
        }
        Some(("check", sub_m)) => {
            Config::new()
                .map_err(Error::from)
                .and_then(|config| check_command(&config, sub_m))
                .unwrap();
        }
        Some(("dump-devices", sub_m)) => {
            Config::new()
                .map_err(Error::from)
                .and_then(|config| dump_devices_command(&config, sub_m))
                .unwrap();
        }
        Some((bad_command, _)) => {
            println!("I did not understand the command {}", bad_command);
        }
        None => {
            println!("{}", app.render_usage());
            println!("Try the help command for more information.");
        }
    }
}
