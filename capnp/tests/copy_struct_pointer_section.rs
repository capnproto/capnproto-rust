#![cfg(feature = "alloc")]

use capnp::message::Builder;
use capnp::schema_capnp::field;
use capnp::{any_pointer_list, text, text_list};

/// The list returned by `raw::get_struct_pointer_section()` is a list of pointers,
/// and copying it must produce a list of pointers, with the pointed-to objects
/// copied too.
#[test]
fn copy_struct_pointer_section() {
    let mut message = Builder::new_default();
    // `Field` has 4 pointers, the first of which is `name`.
    let mut f = message.init_root::<field::Builder>();
    f.set_name("hello");
    let section = capnp::raw::get_struct_pointer_section(f.into_reader());
    assert_eq!(section.len(), 4);
    assert_eq!(section.get(0).get_as::<text::Reader>().unwrap(), "hello");

    let mut message2 = Builder::new_default();
    message2.set_root(section).unwrap();

    let copy: any_pointer_list::Reader = message2.get_root_as_reader().unwrap();
    assert_eq!(copy.len(), 4);
    assert_eq!(copy.get(0).get_as::<text::Reader>().unwrap(), "hello");
    assert!(copy.get(1).is_null());
    assert!(copy.get(2).is_null());
    assert!(copy.get(3).is_null());

    let copy: text_list::Reader = message2.get_root_as_reader().unwrap();
    assert_eq!(copy.get(0).unwrap(), "hello");

    // The original list reports itself as a list of pointers.
    let section = capnp::raw::get_struct_pointer_section(
        message.get_root_as_reader::<field::Reader>().unwrap(),
    );
    assert_eq!(
        capnp::raw::get_list_element_size(section),
        capnp::private::layout::ElementSize::Pointer
    );
}
