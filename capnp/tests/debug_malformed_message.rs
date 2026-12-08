#![cfg(feature = "alloc")]

use capnp::message::{Builder, HeapAllocator};
use capnp::schema_capnp::{node, superclass};
use capnp::{any_pointer, struct_list, text_list};

/// Builds a list of `Superclass` whose pointer fields point to structs.
fn superclass_list() -> Builder<HeapAllocator> {
    let mut message = Builder::new_default();
    {
        let root: any_pointer::Builder = message.init_root();
        let mut list = root.initn_as::<struct_list::Builder<superclass::Owned>>(2);
        list.reborrow().get(0).init_brand();
    }
    message
}

/// Formatting a value with a field that cannot be read used to return an
/// error, which makes `format!()` panic.
#[test]
fn debug_struct_with_unreadable_field() {
    let message = superclass_list();
    // `Parameter` has a single field, `name`, which is its first pointer.
    // In element 0, that pointer points to a struct, not to text.
    let list: struct_list::Reader<node::parameter::Owned> = message.get_root_as_reader().unwrap();
    assert!(list.get(0).get_name().is_err());

    let s = format!("{:?}", list.get(0));
    assert!(s.starts_with("(name = <error: "), "{s}");
    assert!(s.ends_with(">)"), "{s}");

    // The element after the bad one still gets printed.
    let s = format!("{list:?}");
    assert!(s.starts_with("[(name = <error: "), "{s}");
    assert!(s.ends_with(">), ()]"), "{s}");

    // Pretty printing works too.
    let s = format!("{list:#?}");
    assert!(s.contains("name = <error: "), "{s}");
}

#[test]
fn debug_list_with_unreadable_element() {
    let message = superclass_list();
    let list: text_list::Reader = message.get_root_as_reader().unwrap();
    assert!(list.get(0).is_err());
    assert_eq!(list.get(1).unwrap(), "");

    let s = format!("{list:?}");
    assert!(s.starts_with("[<error: "), "{s}");
    assert!(s.ends_with(">, \"\"]"), "{s}");
}
