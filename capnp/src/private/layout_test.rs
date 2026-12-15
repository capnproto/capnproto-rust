// Copyright (c) 2013-2015 Sandstorm Development Group, Inc. and contributors
// Licensed under the MIT License:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

#![allow(clippy::bool_assert_comparison)]

use crate::private::layout::PointerReader;

fn test_at_alignments(words: &[crate::Word], verify: &dyn Fn(PointerReader)) {
    verify(unsafe { PointerReader::get_root_unchecked(words.as_ptr() as *const u8) });

    #[cfg(all(feature = "unaligned", feature = "alloc"))]
    {
        let mut unaligned_data = alloc::vec::Vec::with_capacity((words.len() + 1) * 8);
        for offset in 0..8 {
            unaligned_data.clear();
            unaligned_data.resize(offset, 0);
            unaligned_data.extend(crate::Word::words_to_bytes(words));
            verify(unsafe {
                PointerReader::get_root_unchecked((unaligned_data[offset..]).as_ptr())
            });
        }
    }
}

#[test]
fn root_requires_an_allocated_word() {
    use crate::message::SingleSegmentAllocator;
    use crate::private::arena::{BuilderArena, BuilderArenaImpl};

    let mut words = [crate::word(0, 0, 0, 0, 0, 0, 0, 0)];
    let allocator = SingleSegmentAllocator::new(crate::Word::words_to_bytes_mut(&mut words));
    let mut arena = BuilderArenaImpl::new(allocator);
    arena.allocate_segment(1).unwrap();

    let result = PointerReader::get_root_from_arena(&arena);
    assert!(
        matches!(result, Err(e) if e.kind == crate::ErrorKind::MessageContainsOutOfBoundsPointer)
    );

    assert_eq!(arena.allocate(0, 1), Some(0));
    assert!(
        PointerReader::get_root_from_arena(&arena)
            .unwrap()
            .is_null()
    );
}

#[test]
fn simple_raw_data_struct() {
    let data: &[crate::Word] = &[
        crate::word(0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00),
        crate::word(0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef),
    ];

    test_at_alignments(data, &verify);
    fn verify(reader: PointerReader) {
        let reader = reader.get_struct(None).unwrap();

        assert_eq!(0xefcdab8967452301u64, reader.get_data_field::<u64>(0));
        assert_eq!(0, reader.get_data_field::<u64>(1)); // past end of struct --> default value

        assert_eq!(0x67452301u32, reader.get_data_field::<u32>(0));
        assert_eq!(0xefcdab89u32, reader.get_data_field::<u32>(1));
        assert_eq!(0, reader.get_data_field::<u32>(2)); // past end of struct --> default value

        assert_eq!(0x2301u16, reader.get_data_field::<u16>(0));
        assert_eq!(0x6745u16, reader.get_data_field::<u16>(1));
        assert_eq!(0xab89u16, reader.get_data_field::<u16>(2));
        assert_eq!(0xefcdu16, reader.get_data_field::<u16>(3));
        assert_eq!(0u16, reader.get_data_field::<u16>(4)); // past end of struct --> default value
        // TODO the rest of uints.

        // Bits.
        assert_eq!(reader.get_bool_field(0), true);
        assert_eq!(reader.get_bool_field(1), false);
        assert_eq!(reader.get_bool_field(2), false);
        assert_eq!(reader.get_bool_field(3), false);
        assert_eq!(reader.get_bool_field(4), false);
        assert_eq!(reader.get_bool_field(5), false);
        assert_eq!(reader.get_bool_field(6), false);
        assert_eq!(reader.get_bool_field(7), false);

        assert_eq!(reader.get_bool_field(8), true);
        assert_eq!(reader.get_bool_field(9), true);
        assert_eq!(reader.get_bool_field(10), false);
        assert_eq!(reader.get_bool_field(11), false);
        assert_eq!(reader.get_bool_field(12), false);
        assert_eq!(reader.get_bool_field(13), true);
        assert_eq!(reader.get_bool_field(14), false);
        assert_eq!(reader.get_bool_field(15), false);

        assert_eq!(reader.get_bool_field(63), true);
        assert_eq!(reader.get_bool_field(64), false); // past end of struct --> default value
    }
}

#[test]
fn bool_list() {
    // [true, false, true, false,
    //  true, true, true, false,
    //  false, true]

    let data: &[crate::Word] = &[
        crate::word(0x01, 0x00, 0x00, 0x00, 0x51, 0x00, 0x00, 0x00),
        crate::word(0x75, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
    ];

    test_at_alignments(data, &verify);
    fn verify(pointer_reader: PointerReader) {
        use crate::private::layout::PrimitiveElement;
        use crate::traits::FromPointerReader;

        let reader = pointer_reader
            .get_list(crate::private::layout::ElementSize::Bit, None)
            .unwrap();

        assert_eq!(reader.len(), 10);
        assert_eq!(bool::get(&reader, 0), true);
        assert_eq!(bool::get(&reader, 1), false);
        assert_eq!(bool::get(&reader, 2), true);
        assert_eq!(bool::get(&reader, 3), false);
        assert_eq!(bool::get(&reader, 4), true);
        assert_eq!(bool::get(&reader, 5), true);
        assert_eq!(bool::get(&reader, 6), true);
        assert_eq!(bool::get(&reader, 7), false);
        assert_eq!(bool::get(&reader, 8), false);
        assert_eq!(bool::get(&reader, 9), true);

        let reader =
            crate::primitive_list::Reader::<bool>::get_from_pointer(&pointer_reader, None).unwrap();

        assert_eq!(reader.len(), 10);
        assert_eq!(reader.get(0), true);
        assert_eq!(reader.get(1), false);
        assert_eq!(reader.get(2), true);
        assert_eq!(reader.get(3), false);
        assert_eq!(reader.get(4), true);
        assert_eq!(reader.get(5), true);
        assert_eq!(reader.get(6), true);
        assert_eq!(reader.get(7), false);
        assert_eq!(reader.get(8), false);
        assert_eq!(reader.get(9), true);
    }
}

#[test]
fn struct_size() {
    let data: &[crate::Word] = &[
        crate::word(0x00, 0x00, 0x00, 0x00, 0x2, 0x00, 0x01, 0x00),
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
    ];

    test_at_alignments(data, &verify);
    fn verify(pointer_reader: PointerReader) {
        assert_eq!(pointer_reader.total_size().unwrap().word_count, 3);
    }
}

#[test]
fn struct_list_size() {
    let data: &[crate::Word] = &[
        crate::word(0x01, 0, 0, 0, 0x1f, 0, 0, 0), // inline-composite list. 4 words long.
        crate::word(0x4, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00), // 1 element long
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
        crate::word(0x0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
    ];

    // The list pointer claims that the list consumes four words, but the struct
    // tag says there is only one element and it has a size of one word.
    // So there is an inconsistency! total_size() should report the value computed from
    // the struct tag, because that's what is relevant when the data is copied.

    test_at_alignments(data, &verify);
    fn verify(pointer_reader: PointerReader) {
        assert_eq!(pointer_reader.total_size().unwrap().word_count, 2);
    }
}

#[test]
fn empty_struct_list_size() {
    let data: &[crate::Word] = &[
        // Struct, one pointer
        crate::word(0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00),
        // Inline-composite list, zero words long
        crate::word(0x01, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00),
        // Tag
        crate::word(0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
    ];

    test_at_alignments(data, &verify);
    fn verify(pointer_reader: PointerReader) {
        assert_eq!(2, pointer_reader.total_size().unwrap().word_count);
    }
}

struct TestArena<'a> {
    segments: &'a [&'a [u8]],
    nesting_limit: i32,
    charged_words: core::cell::Cell<usize>,
    last_start: core::cell::Cell<*const u8>,
}

impl<'a> TestArena<'a> {
    fn new(segments: &'a [&'a [u8]], nesting_limit: i32) -> Self {
        Self {
            segments,
            nesting_limit,
            charged_words: core::cell::Cell::new(0),
            last_start: core::cell::Cell::new(core::ptr::null()),
        }
    }
}

unsafe impl crate::private::arena::ReaderArena for TestArena<'_> {
    fn get_segment(&self, id: u32) -> crate::Result<(*const u8, u32)> {
        let seg = self
            .segments
            .get(id as usize)
            .ok_or_else(|| crate::Error::from_kind(crate::ErrorKind::InvalidSegmentId(id)))?;
        Ok((
            seg.as_ptr(),
            u32::try_from(seg.len() / crate::private::units::BYTES_PER_WORD).unwrap(),
        ))
    }

    fn contains_interval(
        &self,
        segment_id: u32,
        start: *const u8,
        size: usize,
    ) -> crate::Result<()> {
        let (seg_start, seg_len) = self.get_segment(segment_id)?;
        if !crate::private::arena::interval_in_segment(
            seg_start as usize,
            seg_len,
            start as usize,
            size,
        ) {
            return Err(crate::Error::from_kind(
                crate::ErrorKind::MessageContainsOutOfBoundsPointer,
            ));
        }
        self.last_start.set(start);
        self.charged_words.set(self.charged_words.get() + size);
        Ok(())
    }

    fn amplified_read(&self, virtual_amount: u64) -> crate::Result<()> {
        self.charged_words
            .set(self.charged_words.get() + usize::try_from(virtual_amount).unwrap());
        Ok(())
    }

    fn nesting_limit(&self) -> i32 {
        self.nesting_limit
    }

    fn size_in_words(&self) -> usize {
        self.segments
            .iter()
            .map(|seg| seg.len() / crate::private::units::BYTES_PER_WORD)
            .sum()
    }
}

#[test]
fn get_from_arena_nonzero_offset_and_segment() {
    use crate::message::{ReaderOptions, SegmentArray};
    use crate::private::arena::ReaderArenaImpl;

    let seg0: &[crate::Word] = &[
        // Word 0: padding
        crate::word(0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff),
        // Word 1: struct pointer (offset 0 -> word 2, 1 data word, 0 pointers)
        crate::word(0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00),
        // Word 2: 0xfedc_ba98_7654_3210u64
        crate::word(0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe),
    ];

    let seg1: &[crate::Word] = &[
        // Word 0: padding
        crate::word(0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa),
        // Word 1: struct pointer (offset 0 -> word 2, 1 data word, 1 pointer)
        crate::word(0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00),
        // Word 2: 0x0123_4567_89ab_cdefu64
        crate::word(0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01),
        // Word 3: single-far pointer to segment 0, word 1 ((1 << 3) | 2 = 0x0a)
        crate::word(0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
    ];

    let verify_segments = |s0: &[u8], s1: &[u8]| {
        let segments = [s0, s1];
        let arena = ReaderArenaImpl::new(SegmentArray::new(&segments), ReaderOptions::new());

        let ptr = unsafe { PointerReader::get_from_arena(&arena, 1, 1, 64) }.unwrap();
        let st = ptr.get_struct(None).unwrap();
        assert_eq!(st.get_data_field::<u64>(0), 0x0123_4567_89ab_cdefu64);

        let remote = st.get_pointer_field(0).get_struct(None).unwrap();
        assert_eq!(remote.get_data_field::<u64>(0), 0xfedc_ba98_7654_3210u64);

        // Also read directly at a non-zero offset in segment 0.
        let direct = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }.unwrap();
        assert_eq!(
            direct.get_struct(None).unwrap().get_data_field::<u64>(0),
            0xfedc_ba98_7654_3210u64
        );
    };

    verify_segments(
        crate::Word::words_to_bytes(seg0),
        crate::Word::words_to_bytes(seg1),
    );

    #[cfg(all(feature = "unaligned", feature = "alloc"))]
    {
        for align_offset in 1..8 {
            let mut b0 = alloc::vec![0u8; align_offset];
            b0.extend_from_slice(crate::Word::words_to_bytes(seg0));
            let mut b1 = alloc::vec![0u8; align_offset];
            b1.extend_from_slice(crate::Word::words_to_bytes(seg1));
            verify_segments(&b0[align_offset..], &b1[align_offset..]);
        }
    }
}

#[test]
fn get_from_arena_bounds_checks_reader_and_null_arena() {
    use crate::ErrorKind;
    use crate::message::{ReaderOptions, SegmentArray};
    use crate::private::arena::{NullArena, ReaderArenaImpl};

    // Aligned empty segment.
    let empty_segs = [crate::Word::words_to_bytes(&[])];
    let empty_arena = ReaderArenaImpl::new(SegmentArray::new(&empty_segs), ReaderOptions::new());
    let err = unsafe { PointerReader::get_from_arena(&empty_arena, 0, 0, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::MessageContainsOutOfBoundsPointer);

    // Two-word segment: offsets 0 and 1 are in bounds, >= 2 are out of bounds.
    let words: &[crate::Word] = &[
        crate::word(0, 0, 0, 0, 0, 0, 0, 0),
        crate::word(0, 0, 0, 0, 0, 0, 0, 0),
    ];
    let segs = [crate::Word::words_to_bytes(words)];
    let arena = ReaderArenaImpl::new(SegmentArray::new(&segs), ReaderOptions::new());
    assert!(
        unsafe { PointerReader::get_from_arena(&arena, 0, 0, 64) }
            .unwrap()
            .is_null()
    );
    assert!(
        unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }
            .unwrap()
            .is_null()
    );

    #[cfg(not(feature = "unaligned"))]
    {
        let unaligned_segs = [&crate::Word::words_to_bytes(words)[1..]];
        let unaligned_arena =
            ReaderArenaImpl::new(SegmentArray::new(&unaligned_segs), ReaderOptions::new());
        let err = unsafe { PointerReader::get_from_arena(&unaligned_arena, 0, 0, 64) }
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::UnalignedSegment);
    }

    for oob in [2, 3, u32::MAX] {
        let err = unsafe { PointerReader::get_from_arena(&arena, 0, oob, 64) }
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::MessageContainsOutOfBoundsPointer);
    }

    for bad_seg in [1, u32::MAX] {
        let err = unsafe { PointerReader::get_from_arena(&arena, bad_seg, 0, 64) }
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::InvalidSegmentId(bad_seg));
    }

    // NullArena rejects all segments.
    let err = unsafe { PointerReader::get_from_arena(&NullArena, 0, 0, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::TriedToReadFromNullArena);
}

#[test]
fn get_from_arena_bounds_checks_builder_arena() {
    use crate::ErrorKind;
    use crate::message::SingleSegmentAllocator;
    use crate::private::arena::{BuilderArena, BuilderArenaImpl};
    use crate::private::layout::{PointerBuilder, StructSize};

    let mut words = [crate::word(0, 0, 0, 0, 0, 0, 0, 0); 3];
    let allocator = SingleSegmentAllocator::new(crate::Word::words_to_bytes_mut(&mut words));
    let mut arena = BuilderArenaImpl::new(allocator);

    // No segments allocated yet.
    let err = unsafe { PointerReader::get_from_arena(&arena, 0, 0, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidSegmentId(0));

    // Segment 0 exists with capacity 3, but 0 allocated words.
    arena.allocate_segment(3).unwrap();
    let err = unsafe { PointerReader::get_from_arena(&arena, 0, 0, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::MessageContainsOutOfBoundsPointer);

    let err = unsafe { PointerReader::get_from_arena(&arena, 1, 0, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidSegmentId(1));

    // Allocate 2 zeroed words: offsets 0 and 1 are allocated (null pointers), offset 2 is not.
    assert_eq!(arena.allocate(0, 2), Some(0));
    assert!(
        unsafe { PointerReader::get_from_arena(&arena, 0, 0, 64) }
            .unwrap()
            .is_null()
    );
    assert!(unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }.is_ok());

    for oob in [2, 3, u32::MAX] {
        let err = unsafe { PointerReader::get_from_arena(&arena, 0, oob, 64) }
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::MessageContainsOutOfBoundsPointer);
    }

    // Initialize a struct at word offset 1 (which allocates word 2 for its data section).
    let (seg_start, _) = arena.get_segment_mut(0);
    let ptr_builder = unsafe {
        PointerBuilder::get_root(
            &mut arena,
            0,
            seg_start.add(crate::private::units::BYTES_PER_WORD),
        )
    };
    let st = ptr_builder.init_struct(StructSize {
        data: 1,
        pointers: 0,
    });
    st.set_data_field::<u64>(0, 0x1122_3344_5566_7788u64);

    let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }.unwrap();
    assert_eq!(
        ptr.get_struct(None).unwrap().get_data_field::<u64>(0),
        0x1122_3344_5566_7788u64
    );
}

#[test]
fn get_from_arena_nesting_limit() {
    use crate::ErrorKind;
    use crate::message::{ReaderOptions, SegmentArray};
    use crate::private::arena::ReaderArenaImpl;

    // Two nested structs: word 0 -> struct (1 ptr at word 1) -> struct (1 data word at word 2).
    let words: &[crate::Word] = &[
        crate::word(0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00),
        crate::word(0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00),
        crate::word(42, 0, 0, 0, 0, 0, 0, 0),
    ];
    let segs = [crate::Word::words_to_bytes(words)];
    // One arena with the default nesting limit (64) reused across different per-pointer limits.
    let arena = ReaderArenaImpl::new(SegmentArray::new(&segs), ReaderOptions::new());

    // nesting_limit <= 0 rejects dereferencing the first struct.
    for limit in [0, -1, i32::MIN] {
        let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 0, limit) }.unwrap();
        let err = ptr.get_struct(None).err().unwrap();
        assert_eq!(
            err.kind,
            ErrorKind::MessageIsTooDeeplyNestedOrContainsCycles
        );
    }

    // nesting_limit = 1 allows outer struct, rejects inner struct and total_size.
    let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 0, 1) }.unwrap();
    let outer = ptr.get_struct(None).unwrap();
    let err = outer.get_pointer_field(0).get_struct(None).err().unwrap();
    assert_eq!(
        err.kind,
        ErrorKind::MessageIsTooDeeplyNestedOrContainsCycles
    );
    let err = ptr.total_size().unwrap_err();
    assert_eq!(err.kind, ErrorKind::MessageIsTooDeeplyNested);

    // Starting at word_offset 1 with nesting_limit = 1 only needs 1 level.
    let inner_ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 1) }.unwrap();
    assert_eq!(
        inner_ptr.get_struct(None).unwrap().get_data_field::<u64>(0),
        42
    );

    // nesting_limit = 2 allows both levels.
    let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 0, 2) }.unwrap();
    let inner = ptr
        .get_struct(None)
        .unwrap()
        .get_pointer_field(0)
        .get_struct(None)
        .unwrap();
    assert_eq!(inner.get_data_field::<u64>(0), 42);
    assert_eq!(ptr.total_size().unwrap().word_count, 2);
}

#[test]
fn get_from_arena_traversal_limit_charging() {
    use crate::ErrorKind;
    use crate::message::{ReaderOptions, SegmentArray};
    use crate::private::arena::ReaderArenaImpl;
    use crate::private::units::BYTES_PER_WORD;

    let words: &[crate::Word] = &[
        crate::word(0, 0, 0, 0, 0, 0, 0, 0),
        // Word 1: struct pointer (offset 0 -> word 2, 1 data word, 0 pointers)
        crate::word(0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00),
        // Word 2: 99u64
        crate::word(99, 0, 0, 0, 0, 0, 0, 0),
    ];
    let bytes = crate::Word::words_to_bytes(words);
    let segs = [bytes];

    // 0-word limit rejects get_from_arena itself (which charges 1 word for the pointer).
    let arena = ReaderArenaImpl::new(
        SegmentArray::new(&segs),
        *ReaderOptions::new().traversal_limit_in_words(Some(0)),
    );
    let err = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::ReadLimitExceeded);

    // 1-word limit allows get_from_arena, then rejects reading the 1-word struct.
    let arena = ReaderArenaImpl::new(
        SegmentArray::new(&segs),
        *ReaderOptions::new().traversal_limit_in_words(Some(1)),
    );
    let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }.unwrap();
    let err = ptr.get_struct(None).err().unwrap();
    assert_eq!(err.kind, ErrorKind::ReadLimitExceeded);

    // 2-word limit allows both the pointer and the 1-word struct.
    let arena = ReaderArenaImpl::new(
        SegmentArray::new(&segs),
        *ReaderOptions::new().traversal_limit_in_words(Some(2)),
    );
    let ptr = unsafe { PointerReader::get_from_arena(&arena, 0, 1, 64) }.unwrap();
    assert_eq!(ptr.get_struct(None).unwrap().get_data_field::<u64>(0), 99);

    // Custom ReaderArena observing exact contains_interval charges.
    let counting = TestArena::new(&segs, 64);
    let ptr = unsafe { PointerReader::get_from_arena(&counting, 0, 1, 64) }.unwrap();
    assert_eq!(counting.charged_words.get(), 1);
    assert_eq!(counting.last_start.get(), unsafe {
        bytes.as_ptr().add(BYTES_PER_WORD)
    });
    assert_eq!(ptr.get_struct(None).unwrap().get_data_field::<u64>(0), 99);
    assert_eq!(counting.charged_words.get(), 2);
}

#[cfg(feature = "alloc")]
#[test]
fn get_from_arena_custom_arena_with_imbued_cap_table() {
    use alloc::boxed::Box;
    use alloc::rc::Rc;

    use crate::ErrorKind;
    use crate::any_pointer;
    use crate::capability::{Promise, Request};
    use crate::private::capability::{ClientHook, ParamsHook, ResultsHook};
    use crate::private::layout::CapTable;

    struct DummyHook {
        id: usize,
        alive: Rc<()>,
    }

    impl DummyHook {
        fn create(id: usize) -> (Box<dyn ClientHook>, Rc<()>) {
            let alive = Rc::new(());
            (
                Box::new(Self {
                    id,
                    alive: alive.clone(),
                }),
                alive,
            )
        }
    }

    impl ClientHook for DummyHook {
        fn add_ref(&self) -> Box<dyn ClientHook> {
            Box::new(Self {
                id: self.id,
                alive: self.alive.clone(),
            })
        }
        fn new_call(
            &self,
            _interface_id: u64,
            _method_id: u16,
            _size_hint: Option<crate::MessageSize>,
        ) -> Request<any_pointer::Owned, any_pointer::Owned> {
            unimplemented!()
        }
        fn call(
            &self,
            _interface_id: u64,
            _method_id: u16,
            _params: Box<dyn ParamsHook>,
            _results: Box<dyn ResultsHook>,
        ) -> Promise<(), crate::Error> {
            unimplemented!()
        }
        fn get_brand(&self) -> usize {
            0
        }
        fn get_ptr(&self) -> usize {
            self.id
        }
        fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
            None
        }
        fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, crate::Error>> {
            None
        }
        fn when_resolved(&self) -> Promise<(), crate::Error> {
            unimplemented!()
        }
    }

    let seg0: &[crate::Word] = &[crate::word(0, 0, 0, 0, 0, 0, 0, 0)];
    let seg1: &[crate::Word] = &[
        // Word 0: padding
        crate::word(0, 0, 0, 0, 0, 0, 0, 0),
        // Word 1: struct pointer (offset 0 -> word 2, 0 data words, 1 pointer)
        crate::word(0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00),
        // Word 2: capability pointer (kind = Other = 3, cap index = 0)
        crate::word(0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
        // Word 3: capability pointer (kind = Other = 3, cap index = 1)
        crate::word(0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00),
    ];
    let segs = [
        crate::Word::words_to_bytes(seg0),
        crate::Word::words_to_bytes(seg1),
    ];
    let arena = TestArena::new(&segs, 16);

    let (cap0, alive0) = DummyHook::create(100);
    let (cap1, alive1) = DummyHook::create(200);
    let caps: CapTable = alloc::vec![Some(cap0), Some(cap1)];

    // Without imbue(), capability index 0 is out of bounds of EMPTY_CAP_TABLE.
    let unimbued = unsafe { PointerReader::get_from_arena(&arena, 1, 1, 16) }.unwrap();
    let err = unimbued
        .get_struct(None)
        .unwrap()
        .get_pointer_field(0)
        .get_capability()
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::MessageContainsInvalidCapabilityPointer);

    // With imbue(), capabilities inside nested structs resolve through the imbued table.
    let mut ptr = unsafe { PointerReader::get_from_arena(&arena, 1, 1, 16) }.unwrap();
    ptr.imbue(&caps);
    let extracted0 = ptr
        .get_struct(None)
        .unwrap()
        .get_pointer_field(0)
        .get_capability()
        .unwrap();
    assert_eq!(extracted0.get_ptr(), 100);
    assert_eq!(Rc::strong_count(&alive0), 3);

    // Direct capability pointer at word offset 3 via any_pointer::Reader::get_as_capability.
    let mut cap_ptr = unsafe { PointerReader::get_from_arena(&arena, 1, 3, 16) }.unwrap();
    cap_ptr.imbue(&caps);
    let extracted1: Box<dyn ClientHook> = any_pointer::Reader::new(cap_ptr)
        .get_as_capability()
        .unwrap();
    assert_eq!(extracted1.get_ptr(), 200);
    assert_eq!(Rc::strong_count(&alive1), 3);
}
