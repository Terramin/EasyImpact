//! Проверка загрузки тайла: cargo run --example tile_probe

use std::time::Duration;

const TILE_BASE: &str = "https://act-webstatic.hoyoverse.com/map_manage/map";
const MAP_ID: i64 = 2;
const VERSION: &str = "bd70cde160dbd523926208d9fa8961a1";

fn main() -> anyhow::Result<()> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(Duration::from_secs(30))
        .build()?;

    for (x, y, z) in [(4i32, 4i32, -4i32), (78, 38, 0), (9, 9, -3)] {
        let prefix = if z < 0 { "N" } else { "P" };
        let name = format!("{x}_{y}_{prefix}{}.png", z.abs());
        let url = format!("{TILE_BASE}/{MAP_ID}/{VERSION}/{name}");
        match client.get(&url).send().and_then(|r| r.error_for_status()) {
            Ok(resp) => {
                let bytes = resp.bytes()?;
                let img = image::load_from_memory(&bytes);
                println!("{name}: {} bytes, decode {:?}", bytes.len(), img.map(|i| (i.width(), i.height())));
            }
            Err(err) => println!("{name}: HTTP error: {err}"),
        }
    }
    Ok(())
}
