#![cfg(all(feature = "alloc", target_pointer_width = "32"))]

use capnp::message::{Builder, HeapAllocator};

// On 32-bit targets, a segment of 2^29 words is 2^32 bytes, which does not fit
// in a `usize`. The byte size used to wrap around to zero when overflow checks
// were disabled, yielding a zero-sized allocation that was then treated as
// having room for 2^29 words.

#[test]
#[should_panic(expected = "is too large to allocate")]
fn max_first_segment_words() {
    let mut message = Builder::new(HeapAllocator::new().first_segment_words(1 << 29));
    message.initn_root::<capnp::data::Builder>(64);
}

#[test]
#[should_panic(expected = "is too large to allocate")]
fn oversized_max_segment_words() {
    let mut message = Builder::new(
        HeapAllocator::new()
            .max_segment_words(u32::MAX)
            .first_segment_words(u32::MAX),
    );
    message.initn_root::<capnp::data::Builder>(64);
}
