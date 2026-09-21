//! Dev helper: render the tray icon for a fixed reading and save it as PNG,
//! so we can eyeball the composite without a display.
fn main() -> anyhow::Result<()> {
    use llmedometer_core::meter::{Capabilities, MeterReading, Status, WindowReading};

    let reading = MeterReading {
        provider: "anthropic".into(),
        display_name: "Anthropic (Claude Max)".into(),
        fetched_at: chrono::Utc::now(),
        windows: vec![
            WindowReading::from_percent("5-hour session", 0.0, None, false),
            WindowReading::from_percent("7-day week", 29.0, None, true),
        ],
        balance: None,
        status: Status::Active,
        notes: vec![],
        capabilities: Capabilities::default(),
    };

    let px = llmedometer_tray::render_icon(&reading);
    let img = image::RgbaImage::from_raw(
        llmedometer_tray::ICON_SIZE as u32,
        llmedometer_tray::ICON_SIZE as u32,
        px.to_vec(),
    )
    .expect("valid icon buffer");
    img.save("/tmp/tray_icon.png")?;
    println!(
        "saved /tmp/tray_icon.png ({}x{})",
        llmedometer_tray::ICON_SIZE,
        llmedometer_tray::ICON_SIZE
    );
    Ok(())
}
