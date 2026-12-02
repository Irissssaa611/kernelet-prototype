// SPDX-License-Identifier: MPL-2.0

//! Report the exec state of an unreaped child of guest init.

use crate::{prelude::*, process::pid_table};

pub(super) fn query(arg: usize) -> Result<i32> {
    let pid = u32::try_from(arg).map_err(|_| errno!(EINVAL))?;
    let child = pid_table::pid_table_mut()
        .get_process(pid)
        .ok_or_else(|| errno!(ESRCH))?;
    if child.parent().pid() != 1 {
        return Err(errno!(ECHILD));
    }
    // Read exit status first so an observed zombie includes its completed exec state.
    let exited = child.status().is_zombie();
    let has_execed = child.has_execed();
    if exited && !has_execed {
        return Err(errno!(ECANCELED, "workload exited before exec"));
    }
    Ok(i32::from(has_execed))
}
