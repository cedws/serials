use clap::Parser;

fn main() {
    if let Err(err) = iso::cli::run(iso::cli::Cli::parse()) {
        iso::ui::error(format!("{err:#}"));
        std::process::exit(1);
    }
}
