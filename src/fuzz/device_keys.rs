//! 模糊测试覆盖任意 HID 报文字节及灯光档位。

use super::*;
use crate::device_control::{LightState, light_command, output_report};
use crate::test_rng::{Rng, iterations, seeds};

/// 解析不同长度和前缀的报文，验证按键和通知前缀。
#[test]
fn any_report_decodes_safely() {
    for seed in seeds(iterations(50000)) {
        let mut rng = Rng::new(seed);
        let n = rng.below(70);
        let mut r = rng.bytes(n);
        if r.len() >= 5 && rng.chance(0.7) {
            r[1] = 0xBB;
            r[2] = 0xCC;
            if rng.chance(0.5) {
                r[3] = rng.below(8) as u8;
                r[4] = rng.below(7) as u8;
            }
        }
        if let Some(_key) = parse_report(&r) {
            assert_eq!(&r[1..4], &[0xBB, 0xCC, 1], "seed {seed}");
        }
        match parse_notice(&r) {
            Some(Notice::McuVersion(v)) => assert_eq!(v.len(), 8, "seed {seed}"),
            Some(_) => assert_eq!(&r[1..3], &[0xBB, 0xCC], "seed {seed}"),
            None => {}
        }
    }
}

/// 任意状态下生成的下一档位均为有效的固件值。
#[test]
fn lamp_level_is_always_one_the_firmware_takes() {
    let light = LightState::default();
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let on = rng.chance(0.5);
        let level = rng.chance(0.7).then(|| rng.next_u64() as u8);
        light.update(on, level);
        if rng.chance(0.05) {
            light.reset();
        }
        let pid = *rng.pick(&[0x0F51, 0x0F8D]);
        let level = light.next_level(pid);
        assert!(
            matches!(level, 0 | 25 | 50 | 70),
            "seed {seed}: level {level}"
        );
        let command = light_command(level != 0, level);
        assert_eq!(command[8], level);
        let len = rng.below(80);
        match output_report(&command, len) {
            Some(report) => {
                assert_eq!(report.len(), len);
                assert_eq!(&report[..9], &command);
                assert!(report[9..].iter().all(|&b| b == 0));
            }
            None => assert!(len < 9, "seed {seed}: {len}"),
        }
    }
}
