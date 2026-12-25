use std::io::IsTerminal;
use std::process::ExitCode;

use vm_init::cli::{parse_args, render_help, render_recover_dns_help, Action, VERSION};

fn detect_color() -> bool {
    if std::env::var_os("VM_INIT_FORCE_COLOR").is_some_and(|v| v == "1") {
        return true;
    }
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let vm_no_color = std::env::var_os("VM_INIT_NO_COLOR").is_some_and(|v| v == "1");
    !no_color && !vm_no_color && std::io::stdout().is_terminal()
}

fn detect_unicode() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Some(val) = std::env::var_os(key) {
            let lower = val.to_string_lossy().to_ascii_lowercase();
            if lower.contains("utf-8") || lower.contains("utf8") {
                return true;
            }
        }
    }
    false
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os()) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    let use_color = detect_color();
    let use_unicode = detect_unicode();

    match args.action {
        Action::Help { repair_dns: true } => {
            print!("{}", render_recover_dns_help(use_color));
            ExitCode::SUCCESS
        }
        Action::Help { repair_dns: false } => {
            print!("{}", render_help(use_color, use_unicode));
            ExitCode::SUCCESS
        }
        Action::Version => {
            println!("vm-init {VERSION}");
            ExitCode::SUCCESS
        }
        Action::InternalWriteUserFile(dest) => {
            match vm_init::runtime::user_exec::internal_write_user_file(
                &dest,
                std::io::stdin().lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            }
        }
        other => {
            eprintln!("Action not yet implemented: {other:?}");
            ExitCode::from(1)
        }
    }
}
