//! Account linking. QR codes are shown only in the terminal.

use super::status::sanitize;
use anyhow::bail;
use qrcode::{QrCode, render::unicode};
use serde_json::Value;
use wa_domain::AccountLabel;
use wa_ipc::{AdminRequest, IpcClient, Role};
use wa_store::Paths;

fn print_pairing(event: &Value) {
    match event["kind"].as_str() {
        Some("qr") => {
            let code = event["code"].as_str().unwrap_or_default();
            match QrCode::new(code.as_bytes()) {
                Ok(qr) => {
                    let image = qr
                        .render::<unicode::Dense1x2>()
                        .dark_color(unicode::Dense1x2::Light)
                        .light_color(unicode::Dense1x2::Dark)
                        .quiet_zone(true)
                        .build();
                    println!(
                        "\n{image}\nScan in WhatsApp > Linked devices > Link a device (valid {}s)\n",
                        event["ttl_secs"]
                    );
                }
                Err(_) => eprintln!("Could not render the QR code."),
            }
        }
        Some("code") => println!(
            "\nEnter this code in WhatsApp > Linked devices > Link with phone number: {}\n",
            sanitize(event["code"].as_str().unwrap_or_default())
        ),
        Some("exhausted") => println!("The QR codes expired. Run the login command again."),
        Some("linked") => println!("Linked."),
        Some("failed") => println!(
            "Linking failed: {}",
            sanitize(event["reason"].as_str().unwrap_or("unknown"))
        ),
        _ => {}
    }
}

pub async fn login(paths: &Paths, label: AccountLabel, use_phone: bool) -> anyhow::Result<()> {
    let mut client = IpcClient::connect(&paths.socket, Role::Cli).await?;
    let result = client
        .admin_stream(AdminRequest::Login { label, use_phone }, |event| {
            print_pairing(&event);
        })
        .await?;
    if result["linked"] != true {
        bail!("the account was not linked");
    }
    Ok(())
}
