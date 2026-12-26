// SPDX-License-Identifier: MPL-2.0

//! Audited leaf messages and bounded inline containers.

use alloc::vec::Vec;
use core::{
    mem::{align_of, size_of},
    ops::{Deref, DerefMut},
};

use crate::{DecodeCx, EncodeCx, abi};

pub type TypeDigest = u64;
pub type ProtocolId = u64;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferError {
    Invalid,
    WouldBlock,
    NoMemory,
    Unsupported,
    Fault,
}

impl TransferError {
    pub fn errno(self) -> i32 {
        match self {
            Self::Invalid => abi::EINVAL,
            Self::WouldBlock => abi::EAGAIN,
            Self::NoMemory => abi::ENOMEM,
            Self::Unsupported => abi::EOPNOTSUPP,
            Self::Fault => abi::EFAULT,
        }
    }
}

pub type BufferError = TransferError;
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    Cancelled = 1,
    BackendDropped = 2,
    Transfer = 3,
}

/// A fixed-size, validated transfer representation.
///
/// # Safety
/// Wire must have C layout, alignment one, no padding, and permit every bit
/// pattern (including zero). Encode must initialize every byte. Decode must
/// validate all semantic constraints and acquire resources only through cx.
/// DIGEST must describe the type name, shape, names/order, child digests and layout.
pub unsafe trait Message: Sized + 'static {
    type Wire: Copy + 'static;
    const DIGEST: TypeDigest;
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError>;
    fn decode(wire: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError>;
}

pub trait Protocol: 'static {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}

/// The 64-bit FNV-1a prime.
pub const FNV_PRIME: u64 = 0x0100_0000_01b3;
pub const FNV_OFFSET: u64 = 0xcbf29ce484222325;
/// Extends a 64-bit FNV-1a digest with bytes.
pub const fn digest_bytes(mut h: u64, s: &[u8]) -> u64 {
    let mut i = 0;
    while i < s.len() {
        h = (h ^ s[i] as u64).wrapping_mul(FNV_PRIME);
        i += 1;
    }
    h
}

pub const fn digest_word(h: u64, word: u64) -> u64 {
    digest_bytes(h, &word.to_le_bytes())
}

pub const fn digest_str(h: u64, s: &[u8]) -> u64 {
    digest_bytes(digest_word(h, s.len() as u64), s)
}

pub const fn digest_layout<W>(h: u64) -> u64 {
    digest_word(
        digest_word(h, size_of::<W>() as u64),
        align_of::<W>() as u64,
    )
}

/// Initializes a wire without exposing uninitialized padding.
pub fn zero_wire<M: Message>() -> M::Wire {
    // SAFETY: Message requires every Wire bit pattern to be valid, with no padding.
    unsafe { core::mem::zeroed() }
}

/// Borrows a byte view of a private, fully initialized wire.
pub fn wire_bytes<M: Message>(wire: &M::Wire) -> &[u8] {
    // SAFETY: Message requires every byte initialized and no padding.
    unsafe { core::slice::from_raw_parts((wire as *const M::Wire).cast(), size_of::<M::Wire>()) }
}

/// Reads only a private snapshot, never concurrently mutable shared storage.
pub fn wire_from_bytes<M: Message>(bytes: &[u8]) -> Result<M::Wire, TransferError> {
    if bytes.len() != size_of::<M::Wire>() {
        return Err(TransferError::Invalid);
    }
    // SAFETY: Length checked, all bit patterns valid; unaligned read supports byte slices.
    Ok(unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast()) })
}
macro_rules! integer {
    ($($t:ty),*) => {$ (
        // SAFETY: Byte arrays have no padding; integer conversion accepts all bits.
        unsafe impl Message for $t {
            type Wire = [u8; size_of::<Self>()];
            const DIGEST: u64 = digest_layout::<Self::Wire>(digest_bytes(FNV_OFFSET, stringify!($t).as_bytes()));
            fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> { Ok(self.to_le_bytes()) }
            fn decode(w: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> { Ok(Self::from_le_bytes(*w)) }
        }
    )*};
}
integer!(u8, u16, u32, u64, i8, i16, i32, i64);
// SAFETY: A byte is valid for every bit pattern; decode checks boolean validity.
unsafe impl Message for bool {
    type Wire = [u8; 1];
    const DIGEST: u64 = digest_layout::<Self::Wire>(digest_bytes(FNV_OFFSET, b"bool"));
    fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        Ok([*self as u8])
    }

    fn decode(w: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        match w[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(TransferError::Invalid),
        }
    }
}

// SAFETY: Empty wire has no invalid values or resources.
unsafe impl Message for () {
    type Wire = [u8; 0];
    const DIGEST: u64 = digest_layout::<Self::Wire>(digest_bytes(FNV_OFFSET, b"unit"));
    fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        Ok([])
    }

    fn decode(_: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        Ok(())
    }
}

// SAFETY: Array layout is contiguous and its elements meet the wire contract.
unsafe impl<T: Message, const N: usize> Message for [T; N] {
    type Wire = [T::Wire; N];
    const DIGEST: u64 = digest_layout::<Self::Wire>(digest_word(
        digest_word(digest_bytes(FNV_OFFSET, b"array"), T::DIGEST),
        N as u64,
    ));
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        core::array::try_from_fn(|i| self[i].encode(cx))
    }

    fn decode(w: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        core::array::try_from_fn(|i| T::decode(&w[i], cx))
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OptionWire<W: Copy> {
    pub present: [u8; 1],
    pub value: W,
}

// SAFETY: All fields have alignment one; only the validated active payload is decoded.
unsafe impl<T: Message> Message for Option<T> {
    type Wire = OptionWire<T::Wire>;
    const DIGEST: u64 =
        digest_layout::<Self::Wire>(digest_word(digest_bytes(FNV_OFFSET, b"option"), T::DIGEST));
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        Ok(match self {
            Some(v) => OptionWire {
                present: [1],
                value: v.encode(cx)?,
            },
            None => OptionWire {
                present: [0],
                value: zero_wire::<T>(),
            },
        })
    }

    fn decode(w: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        match w.present[0] {
            0 => Ok(None),
            1 => Ok(Some(T::decode(&w.value, cx)?)),
            _ => Err(TransferError::Invalid),
        }
    }
}

/// An inline bounded vector. Construction and decoding never allocate.
pub struct BoundedVec<T, const N: usize> {
    len: usize,
    values: [core::mem::MaybeUninit<T>; N],
}

impl<T, const N: usize> Default for BoundedVec<T, N> {
    fn default() -> Self {
        Self {
            len: 0,
            values: [const { core::mem::MaybeUninit::uninit() }; N],
        }
    }
}

impl<T, const N: usize> BoundedVec<T, N> {
    pub fn push(&mut self, value: T) -> Result<(), T> {
        if self.len == N {
            return Err(value);
        }
        self.values[self.len].write(value);
        self.len += 1;
        Ok(())
    }
}

impl<T, const N: usize> Deref for BoundedVec<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: Exactly the prefix len is initialized, and borrowed through self.
        unsafe { core::slice::from_raw_parts(self.values.as_ptr().cast(), self.len) }
    }
}

impl<T, const N: usize> DerefMut for BoundedVec<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: Exactly the prefix len is initialized, and exclusively borrowed.
        unsafe { core::slice::from_raw_parts_mut(self.values.as_mut_ptr().cast(), self.len) }
    }
}

impl<T, const N: usize> Drop for BoundedVec<T, N> {
    fn drop(&mut self) {
        // SAFETY: The prefix is initialized, and each element is dropped once.
        unsafe { core::ptr::drop_in_place(&mut **self) }
    }
}

impl<T, const N: usize, const M: usize> TryFrom<[T; M]> for BoundedVec<T, N> {
    type Error = TransferError;
    fn try_from(values: [T; M]) -> Result<Self, Self::Error> {
        if M > N {
            return Err(TransferError::Invalid);
        }
        let mut out = Self::default();
        for v in values {
            let _ = out.push(v);
        }
        Ok(out)
    }
}

impl<T, const N: usize> TryFrom<Vec<T>> for BoundedVec<T, N> {
    type Error = TransferError;
    fn try_from(values: Vec<T>) -> Result<Self, Self::Error> {
        if values.len() > N {
            return Err(TransferError::Invalid);
        }
        let mut out = Self::default();
        for v in values {
            let _ = out.push(v);
        }
        Ok(out)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BoundedWire<W: Copy, const N: usize> {
    pub len: [u8; 4],
    pub values: [W; N],
}

// SAFETY: No padding; checked lengths and recursive conversion retain/drop all resources.
unsafe impl<T: Message, const N: usize> Message for BoundedVec<T, N> {
    type Wire = BoundedWire<T::Wire, N>;
    const DIGEST: u64 = digest_layout::<Self::Wire>(digest_word(
        digest_word(digest_bytes(FNV_OFFSET, b"bounded"), T::DIGEST),
        N as u64,
    ));
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        let len = u32::try_from(self.len).map_err(|_| TransferError::Invalid)?;
        let mut w = Self::Wire {
            len: len.to_le_bytes(),
            values: [zero_wire::<T>(); N],
        };
        for (dst, src) in w.values.iter_mut().zip(self.iter()) {
            *dst = src.encode(cx)?;
        }
        Ok(w)
    }

    fn decode(w: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        let len = u32::from_le_bytes(w.len) as usize;
        if len > N {
            return Err(TransferError::Invalid);
        }
        let mut out = Self::default();
        for src in &w.values[..len] {
            let _ = out.push(T::decode(src, cx)?);
        }
        Ok(out)
    }
}
