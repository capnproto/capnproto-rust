#![cfg(feature = "alloc")]

use capnp::message::{Builder, HeapAllocator};
use capnp::{data, primitive_list, text_list};

// Lists are limited to 2^29 - 1 elements. Asking for more must panic before
// anything gets allocated. A list of `u32::MAX` eight-byte elements used to
// overflow the size computation for its far-pointer landing pad, which, when
// overflow checks are disabled, wrote the landing pad past the end of the
// segment.

fn full_segment_message() -> Builder<HeapAllocator> {
    // Only enough room for the root pointer.
    Builder::new(HeapAllocator::new().first_segment_words(1))
}

#[test]
#[should_panic(expected = "Lists are limited to 2**29 elements")]
fn init_primitive_list_max_len() {
    let mut message = full_segment_message();
    message.initn_root::<primitive_list::Builder<u64>>(u32::MAX);
}

#[test]
#[should_panic(expected = "Lists are limited to 2**29 elements")]
fn init_pointer_list_max_len() {
    let mut message = full_segment_message();
    message.initn_root::<text_list::Builder>(u32::MAX);
}

#[test]
#[should_panic(expected = "Lists are limited to 2**29 elements")]
fn init_primitive_list_too_long() {
    let mut message = full_segment_message();
    message.initn_root::<primitive_list::Builder<u8>>(1 << 29);
}

#[test]
#[should_panic(expected = "data size too large")]
fn init_data_too_long() {
    let mut message = full_segment_message();
    message.initn_root::<data::Builder>(u32::MAX);
}

#[test]
fn init_list_does_not_allocate_before_panicking() {
    let mut message = full_segment_message();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        message.initn_root::<primitive_list::Builder<u64>>(u32::MAX);
    }));
    assert!(result.is_err());
    let segments = message.get_segments_for_output();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0], &[0u8; 8]);
}
