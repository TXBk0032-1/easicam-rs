//! Fuzz tests for the SC06 HID reports: any bytes the device (or a broken
//! cable) delivers decode safely, and the lamp state stays sensible.

use super::*;
use crate::device_control::{LightState, light_command, light_level, output_report};
use crate::test_rng::{Rng, iterations, seeds};

/// Reports of every length, with the Seewo prefix or near it: decoding
/// never panics, and keys and notices need the prefix.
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

/// Whatever the device reports, the level used to switch the lamp on is
/// one the firmware takes, and switching it off sends no level.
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
        let pid = *rng.pick(&[0x0F51, 0x0F8D, 0x0F6F, 0x0F81, 0x0520]);
        let l = light_level(pid, light.level());
        assert!(matches!(l, 25 | 50 | 70), "seed {seed}: level {l}");
        assert_eq!(light_command(false, l)[8], 0);
        assert_eq!(light_command(true, l)[8], l);
        let len = rng.below(80);
        match output_report(&light_command(true, l), len) {
            Some(report) => {
                assert_eq!(report.len(), len);
                assert_eq!(&report[..9], &light_command(true, l));
                assert!(report[9..].iter().all(|&b| b == 0));
            }
            None => assert!(len < 9, "seed {seed}: {len}"),
        }
    }
}
