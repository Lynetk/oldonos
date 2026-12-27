fn main() {
    std::process::exit(oldonos::service::cli::main(std::env::args().skip(1)));
}
