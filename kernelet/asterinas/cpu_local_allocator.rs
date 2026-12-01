// SPDX-License-Identifier: MPL-2.0

//! Dynamically allocated per-vCPU storage for guest kernel counters.

use alloc::{boxed::Box, vec::Vec};

use ostd::{
    Error, Result,
    cpu::{CpuId, all_cpus, num_cpus},
};

/// One value per virtual CPU in the sandbox.
pub struct CpuLocalBox<T>(Box<[T]>);

impl<T: Sync> CpuLocalBox<T> {
    /// Returns the value for a virtual CPU.
    pub fn get_on_cpu(&self, cpu: CpuId) -> &T {
        &self.0[u32::from(cpu) as usize]
    }
}

/// Initializes one slot for each virtual CPU in CPU ID order.
pub fn alloc_cpu_local<T>(init_values: impl FnMut(CpuId) -> T) -> Result<CpuLocalBox<T>> {
    let mut slots = Vec::new();
    slots
        .try_reserve_exact(num_cpus())
        .map_err(|_| Error::NoMemory)?;
    slots.extend(all_cpus().map(init_values));
    Ok(CpuLocalBox(slots.into_boxed_slice()))
}
