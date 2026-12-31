// SPDX-License-Identifier: MPL-2.0

//! Typed device discovery and queue opening.

use super::*;

pub struct Device<P: Protocol> {
    attachment: u32,
    config: P::Config,
}

/// Discovers and validates every attachment of the requested protocol.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError> {
    const {
        assert!(size_of::<<P::Config as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
    }
    let mut devices = Vec::new();
    for index in 0..abi::MAX_ATTACHMENTS {
        let mut info = abi::DeviceInfo::default();
        // SAFETY: info is an exclusive live DeviceInfo output.
        match unsafe {
            service(
                abi::DISCOVER,
                [P::ID, index as u64, &mut info as *mut _ as u64, 0],
            )
        } {
            Err(TransportError(abi::ENOENT)) => return Ok(devices),
            Err(error) => return Err(error),
            Ok(_) => (),
        }
        if info.abi_version != abi::VERSION
            || info.digests != digests::<P>()
            || info.reserved != 0
            || info.config_len as usize != size_of::<<P::Config as Message>::Wire>()
        {
            return Err(TransportError(abi::EINVAL));
        }
        let mut wire = crate::zero_wire::<P::Config>();
        {
            // SAFETY: wire is live output storage of exactly the requested wire size.
            unsafe {
                service(
                    abi::GET_CONFIG,
                    [
                        info.attachment as u64,
                        &mut wire as *mut _ as u64,
                        info.config_len as u64,
                        0,
                    ],
                )
            }
        }?;
        let config = P::Config::decode(&wire, &mut DecodeCx::default())
            .map_err(|e| TransportError(e.errno()))?;
        devices
            .try_reserve(1)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        devices.push(Device {
            attachment: info.attachment,
            config,
        });
    }
    Ok(devices)
}

impl<P: Protocol> Device<P> {
    pub fn config(&self) -> &P::Config {
        &self.config
    }

    /// Opens a queue. Requires task context, enabled IRQs, and no spin locks.
    pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError> {
        const {
            assert!(size_of::<<P::Request as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
            assert!(size_of::<<P::Reply as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
        }
        if options.depth == 0
            || options.depth > abi::MAX_DEPTH
            || options.buffer_slots > abi::MAX_BUFFER_SLOTS
            || options.max_buffer_pages == 0
            || options.max_buffer_pages > abi::MAX_BUFFER_PAGES
        {
            return Err(TransportError(abi::EINVAL));
        }
        let inner = Inner::try_new(options, discard_reply::<P>)?;

        // Reserve registry space before creating the host queue. Its entry retains
        // the slot table from open through RETIRE, with no allocation in Drop.
        let registry_index = {
            let mut registry = REGISTRY.lock();
            let index = registry
                .iter()
                .position(Option::is_none)
                .ok_or(TransportError(abi::ENOSPC))?;
            registry[index] = Some(inner.clone());
            index
        };
        ostd::typed_io::register_cleanup(cleanup_closed);
        let wire = abi::QueueOptions {
            depth: options.depth,
            buffer_slots: options.buffer_slots,
            max_buffer_pages: options.max_buffer_pages,
            reserved: 0,
            digests: digests::<P>(),
        };
        // SAFETY: wire is initialized QueueOptions retained throughout the call.
        let id = match unsafe {
            service(
                abi::OPEN_QUEUE,
                [self.attachment as u64, &wire as *const _ as u64, 0, 0],
            )
        } {
            Ok(id) => id,
            Err(error) => {
                REGISTRY.lock()[registry_index] = None;
                return Err(error);
            }
        };
        inner.id.store(id, Ordering::Release);
        Ok(Queue {
            inner,
            protocol: PhantomData,
        })
    }
}
