//! 原版 4419 的 ArgumentEngine 按键值对解析参数，键和值均忽略大小写。
use easicam::ipc::Command;

/// 只接受已知来源。守护进程也会因实体键而启动展台，不能据此开启白板模式。
pub fn legacy_command<'a>(mut args: impl Iterator<Item = &'a str>) -> Option<Command> {
    let mut source = None;
    let mut background = false;
    while let Some(key) = args.next() {
        let value = args.next()?;
        if key.eq_ignore_ascii_case("-from") && source.is_none() {
            source = Some(value);
        } else if key.eq_ignore_ascii_case("-call_from_background") && value == "1" && !background {
            background = true;
        } else {
            return None;
        }
    }
    match source {
        Some(value)
            if ["en5", "en3", "en3c"]
                .iter()
                .any(|s| value.eq_ignore_ascii_case(s)) =>
        {
            Some(Command::ShowFromWhiteboard)
        }
        Some(value) if value.eq_ignore_ascii_case("default") => Some(Command::Show),
        None if background => Some(Command::Show),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_launch_is_explicit_and_case_insensitive() {
        for line in [
            "-from en5",
            "-FROM EN3",
            "-from en3C",
            "-call_from_background 1 -from EN5",
        ] {
            assert_eq!(
                legacy_command(line.split_whitespace()),
                Some(Command::ShowFromWhiteboard)
            );
        }
        for line in ["-from default", "-call_from_background 1"] {
            assert_eq!(legacy_command(line.split_whitespace()), Some(Command::Show));
        }
        for line in [
            "",
            "-from",
            "-from other",
            "-from en5 -from default",
            "-from en5 quit",
            "-call_from_background 0",
        ] {
            assert_eq!(legacy_command(line.split_whitespace()), None);
        }
    }
}
