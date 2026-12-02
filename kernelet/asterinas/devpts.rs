// SPDX-License-Identifier: MPL-2.0

//! Apply the OCI bundle's per-mount devpts permissions inside an Asterinas kernelet.

use super::{Gid, InodeMode, Metadata, mkmod};
use crate::prelude::*;

pub(crate) struct MountOptions {
    gid: Gid,
    mode: InodeMode,
    pub(super) ptmx_mode: InodeMode,
}

impl MountOptions {
    pub(super) fn parse(args: Option<&str>) -> Result<Self> {
        let mut options = Self {
            gid: Gid::new_root(),
            mode: mkmod!(u+rw, g+w),
            ptmx_mode: mkmod!(a+rw),
        };
        for option in args.unwrap_or("").split(',') {
            if matches!(option, "" | "newinstance") {
                continue;
            }
            let (key, value) = option.split_once('=').ok_or_else(|| errno!(EINVAL))?;
            match key {
                "gid" => {
                    let gid = value.parse::<u32>().map_err(|_| errno!(EINVAL))?;
                    if gid == u32::MAX {
                        return Err(errno!(EINVAL));
                    }
                    options.gid = Gid::new(gid);
                }
                "mode" | "ptmxmode" => {
                    let mode = u16::from_str_radix(value, 8).map_err(|_| errno!(EINVAL))?;
                    if mode > 0o777 {
                        return Err(errno!(EINVAL));
                    }
                    let mode = InodeMode::from_bits_truncate(mode);
                    if key == "mode" {
                        options.mode = mode;
                    } else {
                        options.ptmx_mode = mode;
                    }
                }
                _ => return Err(errno!(EINVAL, "unknown devpts mount option")),
            }
        }
        Ok(options)
    }

    pub(super) fn slave_metadata(&self, mut metadata: Metadata) -> Metadata {
        metadata.mode = self.mode;
        metadata.gid = self.gid;
        metadata
    }
}
