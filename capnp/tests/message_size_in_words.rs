#![cfg(feature = "alloc")]

use capnp::{MessageSize, data_list, message, schema_capnp::value, serialize, text};

#[test]
fn message_size_in_words() {
    let mut testdata = b"Hello, World!".to_vec();
    let testdata = text::Builder::new(&mut testdata);

    let mut message = message::Builder::new_default();
    message.set_root(testdata.into_reader()).unwrap();
    assert_eq!(message.size_in_words(), 3);

    let buffer = serialize::write_message_to_words(&message);
    assert_eq!(buffer.len(), 32);

    let message =
        serialize::read_message_from_flat_slice(&mut &*buffer, Default::default()).unwrap();
    assert_eq!(message.size_in_words(), 3);
}

#[test]
fn size_before_building_a_list_of_data() {
    let blobs: &[&[u8]] = &[b"", b"a", b"12345678", b"123456789"];
    let mut size = MessageSize::of_struct::<value::Builder>();
    size += MessageSize::of_pointer_list(blobs.iter().copied().map(MessageSize::of_data));

    // Value occupies three words. The list has four pointers and 0 + 1 + 1 + 2 data words.
    assert_eq!(size, MessageSize::words(11));
    let allocator = message::HeapAllocator::new().first_segment_for(size);
    let mut message = message::Builder::new(allocator);
    let mut list = message
        .init_root::<value::Builder>()
        .init_list()
        .initn_as::<data_list::Builder>(4);
    for (i, blob) in blobs.iter().enumerate() {
        list.set(i as u32, blob);
    }
    let reader = message.get_root_as_reader::<value::Reader>().unwrap();
    assert_eq!(reader.total_size().unwrap(), size);
    assert_eq!(message.get_segments_for_output().len(), 1);
    assert_eq!(message.size_in_words(), 12);
}

#[test]
fn text_includes_its_terminator() {
    for text in ["", "1234567", "12345678", "éééé", "123456789"] {
        let mut size = MessageSize::of_struct::<value::Builder>();
        size += MessageSize::of_text(text);
        let mut message = message::Builder::new_default();
        message.init_root::<value::Builder>().set_text(text);
        let reader = message.get_root_as_reader::<value::Reader>().unwrap();
        assert_eq!(reader.total_size().unwrap(), size);
    }
}

#[test]
fn pointer_list_counts_capabilities() {
    let cap = MessageSize {
        word_count: 0,
        cap_count: 1,
    };
    assert_eq!(MessageSize::of_pointer_list([]), MessageSize::words(0));
    let size = MessageSize::of_pointer_list([cap, cap]);
    assert_eq!(size.word_count, 2);
    assert_eq!(size.cap_count, 2);
}
