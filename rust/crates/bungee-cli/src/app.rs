use clap::Subcommand;
use serde_json::{json, Value};
use std::io::{self, Read};

#[derive(Subcommand)]
pub enum Action {
    /// Inspect the official app and receipt store without typing or starting a session.
    Status {
        /// Inspect a specific receipt. A finished task is not proof of its output.
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
        task_id: Option<i64>,
        /// Check an absolute output path on this Mac without creating it.
        #[arg(long, value_parser = absolute_file)]
        save_to: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send one task to the official app. Submission does not imply completion.
    Send {
        /// Read one UTF-8 task from standard input, not the process command line.
        #[arg(long, required = true)]
        stdin: bool,
        /// Submit an existing draft only when it exactly matches stdin. Never overwrite it.
        #[arg(long)]
        submit_matching_draft: bool,
        #[arg(long)]
        json: bool,
    },
}

fn absolute_file(path: &str) -> Result<String, String> {
    let p = std::path::Path::new(path);
    if !p.is_absolute()
        || p.file_name().is_none()
        || path.ends_with('/')
        || path.ends_with("/.")
        || path.chars().any(char::is_control)
    {
        return Err("use an absolute path including a filename".into());
    }
    Ok(path.to_string())
}

const MAX_BYTES: usize = 4096;
fn read_task(input: impl Read) -> Result<String, &'static str> {
    let mut text = String::new();
    input
        .take(MAX_BYTES as u64 + 3)
        .read_to_string(&mut text)
        .map_err(|_| "invalid_utf8")?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.trim().is_empty()
        || text.len() > MAX_BYTES
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("expected_one_nonempty_line_max_4096_bytes");
    }
    Ok(text)
}

#[cfg(target_os = "macos")]
fn invoke(task: Option<&str>, matching: bool, task_id: i64, save_to: Option<&str>) -> Value {
    use std::ffi::{c_char, CStr, CString};
    extern "C" {
        fn bungee_app(
            prompt: *const c_char,
            matching: i32,
            task_id: i64,
            save_to: *const c_char,
        ) -> *mut c_char;
        fn bungee_app_free(result: *mut c_char);
    }
    let text = task.map(|p| CString::new(p).expect("control characters rejected"));
    let path = save_to.map(|p| CString::new(p).expect("control characters rejected"));
    // Swift copies the input synchronously; the returned JSON is owned until bungee_app_free.
    unsafe {
        let p = bungee_app(
            text.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            i32::from(matching),
            task_id,
            path.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
        );
        if !p.is_null() {
            let result = serde_json::from_slice(CStr::from_ptr(p).to_bytes());
            bungee_app_free(p);
            if let Ok(v) = result {
                return v;
            }
        }
    }
    json!({"status":"unconfirmed", "error":"invalid_bridge_response", "exit_code":4})
}

#[cfg(not(target_os = "macos"))]
fn invoke(_: Option<&str>, _: bool, _: i64, _: Option<&str>) -> Value {
    json!({"status":"blocked", "error":"macos_required", "exit_code":3})
}

pub fn run(action: Action) -> u8 {
    let (value, as_json) = match action {
        Action::Status {
            task_id,
            save_to,
            json,
        } => (
            invoke(None, false, task_id.unwrap_or(0), save_to.as_deref()),
            json,
        ),
        Action::Send {
            json,
            submit_matching_draft,
            ..
        } => {
            let result = match read_task(io::stdin().lock()) {
                Ok(s) => invoke(Some(&s), submit_matching_draft, 0, None),
                Err(e) => json!({"status":"invalid", "error":e,"exit_code":2}),
            };
            (result, json)
        }
    };
    if as_json {
        println!("{value}");
    } else {
        println!(
            "bungee app: {}",
            value["status"].as_str().unwrap_or("unknown")
        );
        if let Some(id) = value["task_id"].as_i64() {
            println!("task_id: {id}");
        }
        for key in [
            "task_state",
            "reason",
            "save_target",
            "draft_present",
            "focused",
            "last_task_id",
        ] {
            if let Some(item) = value.get(key) {
                println!("{key}: {item}");
            }
        }
        if let Some(err) = value["error"].as_str() {
            eprintln!("{err}");
        }
    }
    value["exit_code"].as_u64().unwrap_or(1) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_app_commands_without_a_shell_prompt() {
        for args in [
            vec!["bungee", "app", "status", "--json"],
            vec!["bungee", "app", "send", "--stdin", "--json"],
        ] {
            assert!(crate::Cli::try_parse_from(args).is_ok());
        }
        assert!(crate::Cli::try_parse_from(["bungee", "app", "send"]).is_err());
    }

    #[test]
    fn status_flags_are_read_only_and_require_valid_targets() {
        assert!(crate::Cli::try_parse_from([
            "bungee",
            "app",
            "status",
            "--task-id",
            "17",
            "--save-to",
            "/tmp/trip.pptx",
            "--json"
        ])
        .is_ok());
        for (k, v) in [
            ("--task-id", "0"),
            ("--task-id", "-3"),
            ("--save-to", "~/Downloads/x"),
            ("--save-to", "/tmp/"),
        ] {
            assert!(crate::Cli::try_parse_from(["bungee", "app", "status", k, v]).is_err());
        }
        assert!(crate::Cli::try_parse_from([
            "bungee",
            "app",
            "send",
            "--stdin",
            "--task-id",
            "17"
        ])
        .is_err());
    }

    #[test]
    fn one_line_only_no_embedded_submit_or_truncation() {
        assert_eq!(
            read_task("부산 2박 3일\r\n".as_bytes()).unwrap(),
            "부산 2박 3일"
        );
        for bad in ["", " ", "a\nb", "a\r", "x\t", "a\0b", "x\u{2028}y", "z\n\n"] {
            assert!(read_task(bad.as_bytes()).is_err());
        }
        assert!(read_task("a".repeat(MAX_BYTES + 1).as_bytes()).is_err());
    }
}
