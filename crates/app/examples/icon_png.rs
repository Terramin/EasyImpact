//! Утилита: конвертирует исходную иконку (WebP под именем ico.png) в настоящий PNG.
//! Запуск из корня проекта: cargo run --example icon_png

fn main() -> anyhow::Result<()> {
    let bytes = std::fs::read("ico.png")?;
    let img = image::load_from_memory(&bytes)?;
    img.save("crates/app/assets/icon.png")?;
    println!("saved crates/app/assets/icon.png ({}x{})", img.width(), img.height());
    Ok(())
}
