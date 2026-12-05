//! Test harness for the same request boundary used over JNI on Android.
use std::io::{self, BufRead, Write};
fn main() {
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let result = serde_json::from_str::<serde_json::Value>(&line)
            .map_err(|e| e.to_string())
            .and_then(|r| pocket_core::request(&r));
        println!(
            "{}",
            match result {
                Ok(v) => serde_json::json!({"ok":true,"value":v}),
                Err(e) => serde_json::json!({"ok":false,"error":e}),
            }
        );
        io::stdout().flush().unwrap();
    }
}
