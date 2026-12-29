//! `cargo run --example capture-overlay --features gui,capture -- --snap out.png --scene pen`

fn main() -> anyhow::Result<()> {
    dictator::gui::capture::overlay::scenes::run()
}
