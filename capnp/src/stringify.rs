use crate::dynamic_value;
use core::fmt::{self, Formatter};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Indent {
    /// None means everything gets printed on a single line.
    indent: Option<usize>,
}

impl Indent {
    fn no_indent() -> Self {
        Self { indent: None }
    }

    fn enabled() -> Self {
        Self { indent: Some(0) }
    }

    fn next(self) -> Self {
        match self.indent {
            None => self,
            Some(x) => Self {
                indent: Some(x + 1),
            },
        }
    }

    fn maybe_newline(&self, formatter: &mut Formatter) -> Result<(), fmt::Error> {
        match self.indent {
            None => Ok(()),
            Some(indent) => {
                formatter.write_str("\n")?;
                for _ in 0..indent {
                    formatter.write_str("  ")?;
                }
                Ok(())
            }
        }
    }

    fn comma(&self, formatter: &mut Formatter) -> Result<(), fmt::Error> {
        match self.indent {
            None => formatter.write_str(", "),
            Some(_) => formatter.write_str(","),
        }
    }
}

/// Prints a placeholder for a value that could not be read.
///
/// Malformed messages are a normal occurrence, so they must not cause formatting
/// to fail. A `Debug` implementation that returns an error makes `format!()`,
/// `println!()`, and `to_string()` panic.
fn print_error(formatter: &mut Formatter, error: &dyn fmt::Display) -> Result<(), fmt::Error> {
    write!(formatter, "<error: {error}>")
}

fn print_field(
    st: crate::dynamic_struct::Reader,
    field: crate::schema::Field,
    formatter: &mut Formatter,
    indent: Indent,
) -> Result<(), fmt::Error> {
    match field.get_proto().get_name().map(|name| name.to_str()) {
        Ok(Ok(name)) => formatter.write_str(name)?,
        Ok(Err(e)) => print_error(formatter, &e)?,
        Err(e) => print_error(formatter, &e)?,
    }
    formatter.write_str(" = ")?;
    match st.get(field) {
        Ok(value) => print(value, formatter, indent),
        Err(e) => print_error(formatter, &e),
    }
}

/// Returns whether the field should be printed. If we can't tell, then we say
/// that it should be, so that the error shows up when we try to print it.
fn has_field(st: crate::dynamic_struct::Reader, field: crate::schema::Field) -> bool {
    st.has(field).unwrap_or(true)
}

pub(crate) fn print(
    value: dynamic_value::Reader,
    formatter: &mut Formatter,
    indent: Indent,
) -> Result<(), fmt::Error> {
    match value {
        dynamic_value::Reader::Void => formatter.write_str("()"),
        dynamic_value::Reader::Bool(b) => write!(formatter, "{b}"),
        dynamic_value::Reader::Int8(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Int16(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Int32(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Int64(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::UInt8(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::UInt16(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::UInt32(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::UInt64(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Float32(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Float64(x) => write!(formatter, "{x}"),
        dynamic_value::Reader::Enum(e) => {
            let name = match e.get_enumerant() {
                Ok(Some(enumerant)) => match enumerant.get_proto().get_name() {
                    Ok(name) => name.to_str().ok(),
                    Err(_) => None,
                },
                _ => None,
            };
            match name {
                Some(name) => formatter.write_str(name),
                // Fall back to the numeric value.
                None => write!(formatter, "{}", e.get_value()),
            }
        }
        dynamic_value::Reader::Text(t) => write!(formatter, "{t:?}"),
        dynamic_value::Reader::Data(d) => {
            formatter.write_str("0x\"")?;
            for b in d {
                write!(formatter, "{:02x}", *b)?;
            }
            formatter.write_str("\"")
        }
        dynamic_value::Reader::List(list) => {
            if list.is_empty() {
                formatter.write_str("[]")
            } else {
                formatter.write_str("[")?;
                let indent2 = indent.next();
                for (idx, value) in list.iter().enumerate() {
                    indent2.maybe_newline(formatter)?;
                    match value {
                        Ok(value) => print(value, formatter, indent2)?,
                        Err(e) => print_error(formatter, &e)?,
                    }
                    if idx + 1 < list.len() as usize {
                        indent2.comma(formatter)?;
                    }
                }
                indent.maybe_newline(formatter)?;
                formatter.write_str("]")
            }
        }
        dynamic_value::Reader::Struct(st) => {
            let schema = st.get_schema();
            let union_fields = match schema.get_union_fields() {
                Ok(fields) => fields,
                Err(e) => return print_error(formatter, &e),
            };
            let non_union_fields = match schema.get_non_union_fields() {
                Ok(fields) => fields,
                Err(e) => return print_error(formatter, &e),
            };
            if union_fields.len() + non_union_fields.len() == 0 {
                return formatter.write_str("()");
            }
            let active_union_field = match st.which() {
                Ok(field) => field,
                Err(e) => return print_error(formatter, &e),
            };
            formatter.write_str("(")?;
            let indent2 = indent.next();
            // If it's not the default discriminant, then we always need to print it.
            let mut union_field = active_union_field.filter(|&field| {
                field.get_proto().get_discriminant_value() != 0 || has_field(st, field)
            });
            let mut first = true;
            for field in non_union_fields {
                if let Some(ff) = union_field {
                    if ff.get_index() < field.get_index() {
                        // It's time to print the union field.
                        if first {
                            first = false
                        } else {
                            indent2.comma(formatter)?;
                        }
                        indent2.maybe_newline(formatter)?;
                        print_field(st, ff, formatter, indent2)?;
                        union_field = None;
                    }
                }
                if has_field(st, field) {
                    if first {
                        first = false
                    } else {
                        indent2.comma(formatter)?;
                    }
                    indent2.maybe_newline(formatter)?;
                    print_field(st, field, formatter, indent2)?;
                }
            }
            if let Some(ff) = union_field {
                // Union field comes last.
                if !first {
                    indent2.comma(formatter)?;
                }
                indent2.maybe_newline(formatter)?;
                print_field(st, ff, formatter, indent2)?;
            }
            indent.maybe_newline(formatter)?;
            formatter.write_str(")")
        }
        dynamic_value::Reader::AnyPointer(_) => formatter.write_str("<opaque pointer>"),
        dynamic_value::Reader::Capability(_) => formatter.write_str("<external capability>"),
    }
}

impl fmt::Debug for dynamic_value::Reader<'_> {
    fn fmt(&self, f: &mut Formatter) -> Result<(), fmt::Error> {
        let indent = if f.alternate() {
            Indent::enabled()
        } else {
            Indent::no_indent()
        };
        print(*self, f, indent)
    }
}
