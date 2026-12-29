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

use crate::private::arena::GeneratedCodeArena;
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

// A struct pointer that claims four words of data, in a default that has none.
static OUT_OF_BOUNDS_STRUCT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 1] = [crate::word(0, 0, 0, 0, 4, 0, 0, 0)];
    GeneratedCodeArena::new(&WORDS)
};

// A pointer to a list of 100 bytes, in a default that has none.
static OUT_OF_BOUNDS_LIST_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 1] = [crate::word(1, 0, 0, 0, 0x22, 3, 0, 0)];
    GeneratedCodeArena::new(&WORDS)
};

// A valid root struct with one pointer field that points out of bounds.
static NESTED_OUT_OF_BOUNDS_STRUCT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 2] = [
        crate::word(0, 0, 0, 0, 0, 0, 1, 0),
        crate::word(0, 0, 0, 0, 4, 0, 0, 0),
    ];
    GeneratedCodeArena::new(&WORDS)
};

static EMPTY_DEFAULT: GeneratedCodeArena = GeneratedCodeArena::new(&[]);

static NULL_ROOT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 1] = [crate::word(0, 0, 0, 0, 0, 0, 0, 0)];
    GeneratedCodeArena::new(&WORDS)
};

// A struct with one word of data.
static STRUCT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 2] = [
        crate::word(0, 0, 0, 0, 1, 0, 0, 0),
        crate::word(0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef),
    ];
    GeneratedCodeArena::new(&WORDS)
};

// A text default "hi".
static TEXT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 2] = [
        crate::word(1, 0, 0, 0, 26, 0, 0, 0),
        crate::word(b'h', b'i', 0, 0, 0, 0, 0, 0),
    ];
    GeneratedCodeArena::new(&WORDS)
};

// A data default [1, 2, 3].
static DATA_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 2] = [
        crate::word(1, 0, 0, 0, 26, 0, 0, 0),
        crate::word(1, 2, 3, 0, 0, 0, 0, 0),
    ];
    GeneratedCodeArena::new(&WORDS)
};

// A struct with one nested struct.
static NESTED_STRUCT_DEFAULT: GeneratedCodeArena = {
    static WORDS: [crate::Word; 3] = [
        crate::word(0, 0, 0, 0, 0, 0, 1, 0),
        crate::word(0, 0, 0, 0, 1, 0, 0, 0),
        crate::word(42, 0, 0, 0, 0, 0, 0, 0),
    ];
    GeneratedCodeArena::new(&WORDS)
};

fn is_out_of_bounds<T>(result: crate::Result<T>) -> bool {
    matches!(result, Err(e) if e.kind == crate::ErrorKind::MessageContainsOutOfBoundsPointer)
}

#[test]
fn reader_bounds_checks_defaults() {
    use crate::private::layout::ElementSize;

    for default in [
        &OUT_OF_BOUNDS_STRUCT_DEFAULT,
        &OUT_OF_BOUNDS_LIST_DEFAULT,
        &EMPTY_DEFAULT,
    ] {
        let is_struct = core::ptr::eq(default, &OUT_OF_BOUNDS_STRUCT_DEFAULT);
        let is_list = core::ptr::eq(default, &OUT_OF_BOUNDS_LIST_DEFAULT);
        let reader = PointerReader::new_default();
        if !is_list {
            assert!(is_out_of_bounds(
                reader.or_default(default).and_then(|p| p.get_struct())
            ));
        }
        if !is_struct {
            assert!(is_out_of_bounds(
                reader
                    .or_default(default)
                    .and_then(|p| p.get_list(ElementSize::Byte))
            ));
            assert!(is_out_of_bounds(
                reader.or_default(default).and_then(|p| p.get_text())
            ));
            assert!(is_out_of_bounds(
                reader.or_default(default).and_then(|p| p.get_data())
            ));
        }
    }

    // Nested out-of-bounds pointer inside a valid root struct default.
    let outer = PointerReader::new_default()
        .or_default(&NESTED_OUT_OF_BOUNDS_STRUCT_DEFAULT)
        .unwrap()
        .get_struct()
        .unwrap();
    assert!(is_out_of_bounds(outer.get_pointer_field(0).get_struct()));

    // Null-root default behaves like an empty default for every pointer type.
    let null_ptr = PointerReader::new_default()
        .or_default(&NULL_ROOT_DEFAULT)
        .unwrap();
    assert_eq!(0, null_ptr.get_struct().unwrap().get_data_field::<u64>(0));
    assert_eq!(0, null_ptr.get_list(ElementSize::Byte).unwrap().len());
    assert_eq!("", null_ptr.get_text().unwrap());
    assert_eq!(&[] as &[u8], null_ptr.get_data().unwrap());

    // Valid defaults.
    let reader = PointerReader::new_default()
        .or_default(&STRUCT_DEFAULT)
        .unwrap()
        .get_struct()
        .unwrap();
    assert_eq!(0xefcdab8967452301u64, reader.get_data_field::<u64>(0));

    let text = PointerReader::new_default()
        .or_default(&TEXT_DEFAULT)
        .unwrap()
        .get_text()
        .unwrap();
    assert_eq!("hi", text);

    let data = PointerReader::new_default()
        .or_default(&DATA_DEFAULT)
        .unwrap()
        .get_data()
        .unwrap();
    assert_eq!(&[1, 2, 3], data);

    // Nesting limit from the enclosing reader is preserved across defaults.
    let root_word = [crate::word(0, 0, 0, 0, 0, 0, 0, 0)];
    let segments = [crate::Word::words_to_bytes(&root_word)];
    let arena = crate::private::arena::ReaderArenaImpl::new(
        crate::message::SegmentArray::new(&segments),
        *crate::message::ReaderOptions::new().nesting_limit(1),
    );
    let root = PointerReader::get_root_from_arena(&arena).unwrap();
    let outer = root
        .or_default(&NESTED_STRUCT_DEFAULT)
        .unwrap()
        .get_struct()
        .unwrap();
    let err = outer.get_pointer_field(0).get_struct().err().unwrap();
    assert_eq!(
        err.kind,
        crate::ErrorKind::MessageIsTooDeeplyNestedOrContainsCycles
    );
}

#[test]
fn builder_bounds_checks_defaults() {
    use crate::message::SingleSegmentAllocator;
    use crate::private::arena::{BuilderArena, BuilderArenaImpl};
    use crate::private::layout::{ElementSize, PointerBuilder, StructSize};

    let size = StructSize {
        data: 1,
        pointers: 0,
    };
    let mut words = [crate::word(0, 0, 0, 0, 0, 0, 0, 0); 16];
    let allocator = SingleSegmentAllocator::new(crate::Word::words_to_bytes_mut(&mut words));
    let mut arena = BuilderArenaImpl::new(allocator);
    arena.allocate_segment(1).unwrap();
    assert_eq!(arena.allocate(0, 1), Some(0));
    let location = arena.get_segment_mut(0).0;
    let mut root = unsafe { PointerBuilder::get_root(&mut arena, 0, location) };

    for default in [
        &OUT_OF_BOUNDS_STRUCT_DEFAULT,
        &OUT_OF_BOUNDS_LIST_DEFAULT,
        &NESTED_OUT_OF_BOUNDS_STRUCT_DEFAULT,
        &EMPTY_DEFAULT,
    ] {
        assert!(is_out_of_bounds(root.reborrow().or_default(default)));
        assert!(root.is_null());
    }

    // Null-root default leaves the pointer null for list/text/data and initializes structs.
    assert!(root.reborrow().or_default(&NULL_ROOT_DEFAULT).is_ok());
    assert!(root.is_null());
    assert_eq!(
        0,
        root.reborrow()
            .or_default(&NULL_ROOT_DEFAULT)
            .unwrap()
            .get_list(ElementSize::Byte)
            .unwrap()
            .len()
    );
    assert_eq!(
        0,
        root.reborrow()
            .or_default(&NULL_ROOT_DEFAULT)
            .unwrap()
            .get_struct_list(size)
            .unwrap()
            .len()
    );
    assert_eq!(
        "",
        root.reborrow()
            .or_default(&NULL_ROOT_DEFAULT)
            .unwrap()
            .get_text()
            .unwrap()
    );
    assert_eq!(
        &[] as &[u8],
        root.reborrow()
            .or_default(&NULL_ROOT_DEFAULT)
            .unwrap()
            .get_data()
            .unwrap()
    );
    assert!(root.is_null());

    // Valid defaults: struct, text, and data.
    let builder = root
        .reborrow()
        .or_default(&STRUCT_DEFAULT)
        .unwrap()
        .get_struct(size)
        .unwrap();
    assert_eq!(0xefcdab8967452301u64, builder.get_data_field::<u64>(0));
    assert!(!root.is_null());

    root.clear();
    let text = root
        .reborrow()
        .or_default(&TEXT_DEFAULT)
        .unwrap()
        .get_text()
        .unwrap();
    assert_eq!("hi", text);

    root.clear();
    let data = root
        .reborrow()
        .or_default(&DATA_DEFAULT)
        .unwrap()
        .get_data()
        .unwrap();
    assert_eq!(&[1, 2, 3], data);
}

#[cfg(feature = "alloc")]
#[test]
fn builder_default_far_pointer_upgrade_and_rollback() {
    use crate::message::HeapAllocator;
    use crate::private::arena::{BuilderArena, BuilderArenaImpl};
    use crate::private::layout::{PointerBuilder, StructSize};

    // First segment holds only the root pointer, forcing defaults into a second segment
    // via a far pointer.
    let allocator = HeapAllocator::new().first_segment_words(1);
    let mut arena = BuilderArenaImpl::new(allocator);
    arena.allocate_segment(1).unwrap();
    assert_eq!(arena.allocate(0, 1), Some(0));
    let location = arena.get_segment_mut(0).0;
    let mut root = unsafe { PointerBuilder::get_root(&mut arena, 0, location) };

    // Nested OOB default allocated via far pointer must roll back cleanly.
    assert!(is_out_of_bounds(
        root.reborrow()
            .or_default(&NESTED_OUT_OF_BOUNDS_STRUCT_DEFAULT)
    ));
    assert!(root.is_null());

    // Copy 1-word struct default via far pointer, then upgrade it to 2 data words + 1 pointer.
    let upgraded_size = StructSize {
        data: 2,
        pointers: 1,
    };
    let builder = root
        .reborrow()
        .or_default(&STRUCT_DEFAULT)
        .unwrap()
        .get_struct(upgraded_size)
        .unwrap();
    assert_eq!(0xefcdab8967452301u64, builder.get_data_field::<u64>(0));
    assert_eq!(0u64, builder.get_data_field::<u64>(1));
    assert!(builder.is_pointer_field_null(0));

    // Verify the resulting message is still readable through a fresh Reader.
    let reader = root.as_reader().get_struct().unwrap();
    assert_eq!(0xefcdab8967452301u64, reader.get_data_field::<u64>(0));
    assert_eq!(0u64, reader.get_data_field::<u64>(1));
}

#[cfg(feature = "alloc")]
#[test]
fn reader_default_does_not_inherit_cap_table() {
    use alloc::boxed::Box;

    use crate::capability::{Promise, Request};
    use crate::private::capability::{ClientHook, ParamsHook, ResultsHook};
    use crate::private::layout::CapTable;

    struct DummyHook;
    impl ClientHook for DummyHook {
        fn add_ref(&self) -> Box<dyn ClientHook> {
            Box::new(Self)
        }
        fn new_call(
            &self,
            _interface_id: u64,
            _method_id: u16,
            _size_hint: Option<crate::MessageSize>,
        ) -> Request<crate::any_pointer::Owned, crate::any_pointer::Owned> {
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
            0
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

    static CAP_IN_STRUCT_DEFAULT: GeneratedCodeArena = {
        static WORDS: [crate::Word; 2] = [
            crate::word(0, 0, 0, 0, 0, 0, 1, 0),
            crate::word(3, 0, 0, 0, 0, 0, 0, 0),
        ];
        GeneratedCodeArena::new(&WORDS)
    };

    let cap_table: CapTable = vec![Some(Box::new(DummyHook))];

    let mut root = PointerReader::new_default();
    root.imbue(&cap_table);
    let s = root
        .or_default(&CAP_IN_STRUCT_DEFAULT)
        .unwrap()
        .get_struct()
        .unwrap();
    let err = s.get_pointer_field(0).get_capability().err().unwrap();
    assert_eq!(
        err.kind,
        crate::ErrorKind::MessageContainsInvalidCapabilityPointer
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
        let reader = reader.get_struct().unwrap();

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
            .get_list(crate::private::layout::ElementSize::Bit)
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
            crate::primitive_list::Reader::<bool>::get_from_pointer(&pointer_reader).unwrap();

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
