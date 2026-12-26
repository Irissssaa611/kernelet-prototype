// SPDX-License-Identifier: MPL-2.0

#![forbid(unsafe_code)]
#![cfg(not(feature = "host"))]
use typed_io::{BoundedVec, DecodeCx, EncodeCx, Message, TransferError};

#[derive(Debug, Message, PartialEq)]
struct Named {
    word: u64,
    flag: bool,
}

#[derive(Debug, Message, PartialEq)]
struct Pair(u16, Option<i32>);
#[derive(Debug, Message, PartialEq)]
struct Unit;
#[derive(Debug, Message, PartialEq)]
enum Choice {
    Empty,
    Tuple(u16, bool),
    Named { value: Option<u64> },
}

fn roundtrip<T: Message + PartialEq + core::fmt::Debug>(value: T) {
    let wire = value.encode(&mut EncodeCx::default()).unwrap();
    assert_eq!(T::decode(&wire, &mut DecodeCx::default()).unwrap(), value);
}

#[test]
fn round_trips() {
    roundtrip(Named {
        word: u64::MAX,
        flag: true,
    });
    roundtrip(Pair(9, Some(-7)));
    roundtrip(Unit);
    roundtrip(Choice::Empty);
    roundtrip(Choice::Tuple(4, false));
    roundtrip(Choice::Named { value: None });
    roundtrip([1u32, 3, 9]);
}

#[test]
fn invalid_tags_and_fields() {
    let mut w = Choice::Empty.encode(&mut EncodeCx::default()).unwrap();
    w.tag = 88u32.to_le_bytes();
    assert!(Choice::decode(&w, &mut DecodeCx::default()).is_err());
    assert_eq!(
        bool::decode(&[2], &mut DecodeCx::default()),
        Err(TransferError::Invalid)
    );
    let mut w = Some(3u32).encode(&mut EncodeCx::default()).unwrap();
    w.present = [3];
    assert!(Option::<u32>::decode(&w, &mut DecodeCx::default()).is_err());
}

#[test]
fn bounded_lengths_and_unused_bytes() {
    assert!(BoundedVec::<u8, 1>::try_from([1, 2]).is_err());
    assert!(BoundedVec::<u8, 1>::try_from(vec![1, 2]).is_err());
    let value = BoundedVec::<u16, 4>::try_from([1, 2]).unwrap();
    let mut w = value.encode(&mut EncodeCx::default()).unwrap();
    assert_eq!(w.values[2..], [[0, 0]; 2]);
    let decoded = BoundedVec::<u16, 4>::decode(&w, &mut DecodeCx::default()).unwrap();
    assert_eq!(&*decoded, &[1, 2]);
    w.len = 5u32.to_le_bytes();
    assert!(BoundedVec::<u16, 4>::decode(&w, &mut DecodeCx::default()).is_err());
}

#[test]
fn digest_changes_with_names_and_order() {
    mod a {
        #[derive(typed_io::Message)]
        pub struct X {
            pub first: u8,
            pub second: u16,
        }
    }
    mod b {
        #[derive(typed_io::Message)]
        pub struct X {
            pub second: u16,
            pub first: u8,
        }
    }
    mod c {
        #[derive(typed_io::Message)]
        pub struct X {
            pub renamed: u8,
            pub second: u16,
        }
    }
    assert_ne!(a::X::DIGEST, b::X::DIGEST);
    assert_ne!(a::X::DIGEST, c::X::DIGEST);
    assert_ne!(<[u8; 1]>::DIGEST, <[u8; 2]>::DIGEST);
}

#[test]
fn buffer_descriptor_has_the_shared_little_endian_encoding() {
    use typed_io::abi::BufferDescriptor;
    let bytes = core::array::from_fn(|i| i as u8);
    let descriptor = BufferDescriptor {
        paddr: 0x0706050403020100,
        len: 0x0f0e0d0c0b0a0908,
        slot: 0x13121110,
        access: 0x17161514,
    };
    assert_eq!(descriptor.to_wire(), bytes);
    let decoded = BufferDescriptor::from_wire(&bytes);
    assert_eq!(
        (decoded.paddr, decoded.len, decoded.slot, decoded.access),
        (
            descriptor.paddr,
            descriptor.len,
            descriptor.slot,
            descriptor.access
        )
    );
}
