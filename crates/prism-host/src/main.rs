fn main() -> anyhow::Result<()> {
    prism_host::run_cli_from(std::env::args_os())
}
