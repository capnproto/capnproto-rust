#![cfg(feature = "alloc")]

use capnp::message::{Builder, HeapAllocator};
use capnp::schema_capnp::{field, type_};
use capnp::{any_pointer, struct_list, text_list};

/// A struct list can be accessed as a pointer list, yielding the first pointer
/// of each element. A reader derived from such a list builder must see the
/// same pointers that the builder does.
#[test]
fn struct_list_as_text_list_builder_into_reader() {
    let mut message = Builder::new_default();
    {
        let root: any_pointer::Builder = message.init_root();
        // `Field` has 3 data words and 4 pointers, the first of which is `name`.
        let mut list = root.initn_as::<struct_list::Builder<field::Owned>>(3);
        list.reborrow().get(0).set_name("zero");
        list.reborrow().get(1).set_name("one");
        list.reborrow().get(2).set_name("two");
    }

    let root: any_pointer::Builder = message.get_root().unwrap();
    let mut list: text_list::Builder = root.get_as().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list.reborrow().get(0).unwrap(), "zero");
    assert_eq!(list.reborrow().get(1).unwrap(), "one");
    assert_eq!(list.reborrow().get(2).unwrap(), "two");

    list.set(1, "uno");

    let reader = list.into_reader();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.get(0).unwrap(), "zero");
    assert_eq!(reader.get(1).unwrap(), "uno");
    assert_eq!(reader.get(2).unwrap(), "two");

    // Copying the list elsewhere must preserve it too.
    let mut message2 = Builder::new_default();
    message2.set_root(reader).unwrap();
    let copy: struct_list::Reader<field::Owned> = message2.get_root_as_reader().unwrap();
    assert_eq!(copy.len(), 3);
    assert_eq!(copy.get(1).get_name().unwrap(), "uno");
}

/// When the data section is at least as large as the pointer section, the
/// reader used to look for the pointer past the end of the element. Here the
/// element is the last thing in its segment, so that would be out of bounds.
#[test]
fn struct_list_as_text_list_reader_stays_in_bounds() {
    // Root pointer + tag + one `Type` (3 data words, 1 pointer).
    let mut message = Builder::new(HeapAllocator::new().first_segment_words(6));
    {
        let root: any_pointer::Builder = message.init_root();
        root.initn_as::<struct_list::Builder<type_::Owned>>(1);
    }
    assert_eq!(message.get_segments_for_output().len(), 1);

    let root: any_pointer::Builder = message.get_root().unwrap();
    let list: text_list::Builder = root.get_as().unwrap();
    let reader = list.into_reader();
    assert_eq!(reader.len(), 1);
    assert_eq!(reader.get(0).unwrap(), "");
}
