//! Probe: does an unbundled binary get a visible notification, from a
//! terminal and from a launchd agent?

use mac_notification_sys::Notification;

fn main() {
    match Notification::new()
        .title("Plugboard probe")
        .message("If you can see this, notifications work from this launch context.")
        .send()
    {
        Ok(_) => println!("sent"),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
