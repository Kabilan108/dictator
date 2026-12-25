fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    dictator::gui::capture::picker::demo::run(&args)
}
