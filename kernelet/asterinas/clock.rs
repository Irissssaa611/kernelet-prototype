// SPDX-License-Identifier: MPL-2.0

//! Guest wall clock calibration using the endovisor boot sample.

use core::time::Duration;

use crate::SystemTime;

pub(super) fn read_clock(cycles: u64, frequency_hz: u64) -> SystemTime {
    let boot = ostd::boot::boot_info();
    // The driver can delay carrier startup after the endovisor samples
    // the clock. Account for the whole interval even if it exceeds the
    // periodic clocksource update window.
    let elapsed_cycles = cycles.saturating_sub(boot.realtime_tsc);
    let nanos = u128::from(elapsed_cycles % frequency_hz) * Duration::from_secs(1).as_nanos()
        / u128::from(frequency_hz);
    let delay = Duration::new(elapsed_cycles / frequency_hz, nanos as u32);
    SystemTime::new(Duration::from_nanos(boot.realtime_ns)) + delay
}
