// SPDX-License-Identifier: MPL-2.0

//! Guest namespace and root-directory handles used during container startup.
//! PID 1 prepares the workload in its requested view.
//! After forking, PID 1 can restore its original view and a hook worker can enter the prepared
//! one.

use std::{
    fs::{self, File},
    io,
    os::fd::AsRawFd,
};

use runkl_protocol::spec::NAMESPACE_TYPES;

use crate::{check, filesystem, spec};

const ROOT: &str = "/run/runkl-proc";

/// Open handles that pin a root directory and the selected namespaces across chroot and fork.
struct View {
    descriptors: Vec<(i32, File)>,
    root: File,
}

impl View {
    /// Opens the calling task's selected namespace files through the bootstrap procfs and pins its
    /// root.
    fn save(flags: i32) -> io::Result<Self> {
        let mut descriptors = Vec::new();
        for &(_, flag, name) in NAMESPACE_TYPES {
            if flags & flag != 0 {
                descriptors.push((flag, File::open(format!("{ROOT}/self/ns/{name}"))?));
            }
        }
        Ok(Self {
            descriptors,
            root: File::open("/")?,
        })
    }

    /// Joins the saved namespaces, then changes the calling task's root and cwd.
    /// A failed transition may already have changed some namespaces.
    fn enter(&self) -> io::Result<()> {
        for (flag, file) in &self.descriptors {
            // SAFETY: The live namespace file matches the saved namespace type flag.
            check(unsafe { libc::setns(file.as_raw_fd(), *flag) })?;
        }
        check(unsafe { libc::fchdir(self.root.as_raw_fd()) })?;
        // SAFETY: The static path remains NUL-terminated for the call.
        check(unsafe { libc::chroot(c".".as_ptr()) })?;
        std::env::set_current_dir("/")
    }
}

/// The two views pinned while a workload has private namespaces.
struct PrivateViews {
    agent: View,
    workload: View,
}

/// The agent and workload views, when the specification requests private namespaces.
#[derive(Default)]
pub(crate) struct Namespaces {
    views: Option<PrivateViews>,
}

impl Namespaces {
    /// Pins the initial view, unshares the requested namespaces and pins the resulting view.
    /// An empty request needs no handles.
    /// Unsupported namespace flags fail before unshare.
    pub(crate) fn unshare(flags: u32) -> io::Result<Self> {
        if flags == 0 {
            return Ok(Self { views: None });
        }
        let flags = flags as i32;
        let supported = NAMESPACE_TYPES
            .iter()
            .fold(0, |set, (_, flag, _)| set | flag);
        if flags & !supported != 0 {
            return Err(spec::invalid("unsupported guest namespace flags"));
        }
        fs::create_dir_all(ROOT)?;
        filesystem::mount(
            "proc",
            ROOT,
            "proc",
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            "",
        )?;
        let initial = View::save(flags)?;
        check(unsafe { libc::unshare(flags) })?;
        let workload = View::save(flags)?;
        Ok(Self {
            views: Some(PrivateViews {
                agent: initial,
                workload,
            }),
        })
    }

    /// Pins the workload root after chroot so subsequent hook workers enter that root.
    pub(crate) fn save_workload_root(&mut self) -> io::Result<()> {
        if let Some(views) = &mut self.views {
            views.workload.root = File::open("/")?;
        }
        Ok(())
    }

    /// Restores the agent's view when startup unshared namespaces.
    /// Without private namespaces, PID 1 stays in the workload root after the fork.
    pub(crate) fn restore_agent(&self) -> io::Result<()> {
        if let Some(views) = &self.views {
            views.agent.enter()?;
        }
        Ok(())
    }

    /// Moves a hook worker into the workload view captured during preparation.
    pub(crate) fn enter_workload(self) -> io::Result<()> {
        if let Some(views) = &self.views {
            views.workload.enter()?;
        }
        Ok(())
    }
}
