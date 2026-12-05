//! Desktop entry point: opening the app starts the player without a subcommand.
fn main() {
    let args: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "command-line argument is not valid UTF-8",
                )
            })
        })
        .collect()
    {
        Ok(args) => args,
        Err(error) => {
            eprintln!("FVid: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = fvid::player::run(args) {
        eprintln!("FVid: {error}");
        std::process::exit(1);
    }
}
