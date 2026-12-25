//! Decoding a postcard frame within a memory budget.
//!
//! A few bytes on the wire can stand for much more memory: an empty string is one byte of
//! postcard and 24 bytes of `String`, a unit enum variant one byte and the size of its largest
//! variant. [`take_from_bytes`] decodes as postcard does, while charging what each value
//! allocates against a budget, and fails once the budget is spent:
//!
//! - an element of a sequence ([`Vec`], a set, `Box<[T]>`): twice the element's size (a vector
//!   may hold twice the capacity it needs), at least 1 byte, so a sequence of zero-sized
//!   values is bounded too;
//! - an entry of a map: twice its key's and its value's sizes, plus [`ALLOC`];
//! - a string or byte string: its length, plus [`ALLOC`] when not empty;
//! - each sequence or map: [`ALLOC`].
//!
//! Elements of tuples, arrays and structs are part of the value that holds them, so they are
//! not charged again.

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use std::cell::Cell;
use std::fmt;

/// What one heap allocation is charged besides its contents.
pub const ALLOC: usize = 16;

/// A budget, spent as values are decoded.
struct Budget {
    left: Cell<usize>,
    spent: Cell<bool>,
}

impl Budget {
    fn take<E: de::Error>(&self, n: usize) -> Result<(), E> {
        match self.left.get().checked_sub(n) {
            Some(left) => {
                self.left.set(left);
                Ok(())
            }
            None => {
                self.spent.set(true);
                Err(E::custom("over the decoding budget"))
            }
        }
    }

    fn element<E: de::Error, T>(&self) -> Result<(), E> {
        self.take((2 * std::mem::size_of::<T>()).max(1))
    }

    fn text<E: de::Error>(&self, len: usize) -> Result<(), E> {
        self.take(if len == 0 { 0 } else { len + ALLOC })
    }
}

/// Why a frame was not decoded.
#[derive(Debug)]
pub enum Error {
    /// Its values would take more than the budget.
    OverBudget(usize),
    /// It is not a valid encoding.
    Postcard(postcard::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::OverBudget(b) => write!(
                f,
                "the message would take more than {} MiB of memory decoded",
                b >> 20
            ),
            Error::Postcard(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// Decode a `T` from the start of `bytes` with postcard, its values charged against `budget`
/// bytes: the value and the bytes after it.
pub fn take_from_bytes<'a, T: de::Deserialize<'a>>(
    bytes: &'a [u8],
    budget: usize,
) -> Result<(T, &'a [u8]), Error> {
    let b = Budget {
        left: Cell::new(budget),
        spent: Cell::new(false),
    };
    let mut d = postcard::Deserializer::from_bytes(bytes);
    match T::deserialize(Bounded { d: &mut d, b: &b }) {
        Ok(t) => Ok((t, d.finalize().map_err(Error::Postcard)?)),
        Err(_) if b.spent.get() => Err(Error::OverBudget(budget)),
        Err(e) => Err(Error::Postcard(e)),
    }
}

/// A deserializer whose values are charged against `b`.
struct Bounded<'b, D> {
    d: D,
    b: &'b Budget,
}

/// A visitor whose sequences and maps are charged per element when `heap` (they are
/// collections, not tuples or structs).
struct Visit<'b, V> {
    v: V,
    b: &'b Budget,
    heap: bool,
}

/// A seed whose value is decoded by a [`Bounded`].
struct Seed<'b, S> {
    s: S,
    b: &'b Budget,
}

/// Sequence, map and enum accesses that decode through [`Bounded`].
struct Access<'b, A> {
    a: A,
    b: &'b Budget,
    heap: bool,
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Seed<'_, S> {
    type Value = S::Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<S::Value, D::Error> {
        self.s.deserialize(Bounded { d, b: self.b })
    }
}

macro_rules! forward_inline {
    ($($name:ident),*) => {$(
        fn $name<V: Visitor<'de>>(self, v: V) -> Result<V::Value, D::Error> {
            self.d.$name(Visit { v, b: self.b, heap: false })
        }
    )*};
}

impl<'de, 'b, D: Deserializer<'de>> Deserializer<'de> for Bounded<'b, D> {
    type Error = D::Error;

    forward_inline!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_identifier,
        deserialize_ignored_any
    );

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_unit_struct(name, v)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_newtype_struct(name, v)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, D::Error> {
        self.b.take(ALLOC)?;
        let v = Visit {
            v,
            b: self.b,
            heap: true,
        };
        self.d.deserialize_seq(v)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_tuple(len, v)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        v: V,
    ) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_tuple_struct(name, len, v)
    }

    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, D::Error> {
        self.b.take(ALLOC)?;
        let v = Visit {
            v,
            b: self.b,
            heap: true,
        };
        self.d.deserialize_map(v)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_struct(name, fields, v)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, D::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.d.deserialize_enum(name, variants, v)
    }

    fn is_human_readable(&self) -> bool {
        self.d.is_human_readable()
    }
}

macro_rules! forward_visit {
    ($($name:ident: $t:ty),*) => {$(
        fn $name<E: de::Error>(self, x: $t) -> Result<V::Value, E> {
            self.v.$name(x)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Visit<'_, V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.v.expecting(f)
    }

    forward_visit!(
        visit_bool: bool,
        visit_i8: i8,
        visit_i16: i16,
        visit_i32: i32,
        visit_i64: i64,
        visit_i128: i128,
        visit_u8: u8,
        visit_u16: u16,
        visit_u32: u32,
        visit_u64: u64,
        visit_u128: u128,
        visit_f32: f32,
        visit_f64: f64,
        visit_char: char
    );

    fn visit_str<E: de::Error>(self, x: &str) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_str(x)
    }

    fn visit_borrowed_str<E: de::Error>(self, x: &'de str) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_borrowed_str(x)
    }

    fn visit_string<E: de::Error>(self, x: String) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_string(x)
    }

    fn visit_bytes<E: de::Error>(self, x: &[u8]) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_bytes(x)
    }

    fn visit_borrowed_bytes<E: de::Error>(self, x: &'de [u8]) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_borrowed_bytes(x)
    }

    fn visit_byte_buf<E: de::Error>(self, x: Vec<u8>) -> Result<V::Value, E> {
        self.b.text(x.len())?;
        self.v.visit_byte_buf(x)
    }

    fn visit_none<E: de::Error>(self) -> Result<V::Value, E> {
        self.v.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<V::Value, D::Error> {
        self.v.visit_some(Bounded { d, b: self.b })
    }

    fn visit_unit<E: de::Error>(self) -> Result<V::Value, E> {
        self.v.visit_unit()
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<V::Value, D::Error> {
        self.v.visit_newtype_struct(Bounded { d, b: self.b })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<V::Value, A::Error> {
        self.v.visit_seq(Access {
            a,
            b: self.b,
            heap: self.heap,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<V::Value, A::Error> {
        self.v.visit_map(Access {
            a,
            b: self.b,
            heap: self.heap,
        })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, a: A) -> Result<V::Value, A::Error> {
        self.v.visit_enum(Access {
            a,
            b: self.b,
            heap: false,
        })
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Access<'_, A> {
    type Error = A::Error;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        s: S,
    ) -> Result<Option<S::Value>, A::Error> {
        let got = self.a.next_element_seed(Seed { s, b: self.b })?;
        if self.heap && got.is_some() {
            self.b.element::<A::Error, S::Value>()?;
        }
        Ok(got)
    }

    fn size_hint(&self) -> Option<usize> {
        self.a.size_hint()
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Access<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        k: K,
    ) -> Result<Option<K::Value>, A::Error> {
        let got = self.a.next_key_seed(Seed { s: k, b: self.b })?;
        if self.heap && got.is_some() {
            self.b.element::<A::Error, K::Value>()?;
            self.b.take(ALLOC)?;
        }
        Ok(got)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, s: S) -> Result<S::Value, A::Error> {
        let got = self.a.next_value_seed(Seed { s, b: self.b })?;
        if self.heap {
            self.b.element::<A::Error, S::Value>()?;
        }
        Ok(got)
    }

    fn size_hint(&self) -> Option<usize> {
        self.a.size_hint()
    }
}

impl<'de, 'b, A: EnumAccess<'de>> EnumAccess<'de> for Access<'b, A> {
    type Error = A::Error;
    type Variant = Access<'b, A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        s: S,
    ) -> Result<(S::Value, Self::Variant), A::Error> {
        let (v, rest) = self.a.variant_seed(Seed { s, b: self.b })?;
        Ok((
            v,
            Access {
                a: rest,
                b: self.b,
                heap: false,
            },
        ))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Access<'_, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        self.a.unit_variant()
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, s: S) -> Result<S::Value, A::Error> {
        self.a.newtype_variant_seed(Seed { s, b: self.b })
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, A::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.a.tuple_variant(len, v)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, A::Error> {
        let v = Visit {
            v,
            b: self.b,
            heap: false,
        };
        self.a.struct_variant(fields, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    enum Shape {
        Dot,
        Line(u32, u32),
        Box { w: u64, h: u64, name: String },
        Many(Vec<String>),
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct All {
        a: Option<Box<Shape>>,
        b: Vec<Shape>,
        c: BTreeMap<String, Vec<u8>>,
        #[serde(with = "serde_bytes_like")]
        d: Vec<u8>,
        e: [u16; 3],
        f: (char, i128, f64),
        g: (),
    }

    mod serde_bytes_like {
        pub fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
            s.serialize_bytes(v)
        }
        pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
            struct V;
            impl serde::de::Visitor<'_> for V {
                type Value = Vec<u8>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("bytes")
                }
                fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                    Ok(v.to_vec())
                }
            }
            d.deserialize_bytes(V)
        }
    }

    fn sample() -> All {
        All {
            a: Some(Box::new(Shape::Box {
                w: 1,
                h: u64::MAX,
                name: "box".into(),
            })),
            b: vec![
                Shape::Dot,
                Shape::Line(3, 4),
                Shape::Many(vec!["x".into(), String::new()]),
            ],
            c: [("k".to_string(), vec![1, 2, 3])].into_iter().collect(),
            d: vec![9; 100],
            e: [1, 2, 3],
            f: ('é', -5, 0.5),
            g: (),
        }
    }

    /// Within its budget a value decodes as plain postcard decodes it, with the bytes after it.
    #[test]
    fn decodes_as_postcard_does() {
        let v = sample();
        let mut bytes = postcard::to_stdvec(&v).unwrap();
        bytes.push(7);
        let (got, rest) = take_from_bytes::<All>(&bytes, 1 << 20).unwrap();
        assert_eq!(got, v);
        assert_eq!(rest, [7]);
        assert!(matches!(
            take_from_bytes::<All>(&bytes[..3], 1 << 20),
            Err(Error::Postcard(_))
        ));
    }

    /// A million empty strings are about a megabyte on the wire and 24 MB decoded: over a
    /// 16 MiB budget, while the same count of bytes in one string is not.
    #[test]
    fn many_empty_strings_are_over_budget() {
        let many: Vec<String> = vec![String::new(); 1 << 20];
        let bytes = postcard::to_stdvec(&many).unwrap();
        assert!(bytes.len() < (1 << 20) + 8);
        let e = take_from_bytes::<Vec<String>>(&bytes, 16 << 20).unwrap_err();
        assert!(matches!(e, Error::OverBudget(_)), "{e}");
        assert!(e.to_string().contains("more than 16 MiB"), "{e}");
        let one = "x".repeat(1 << 20);
        let bytes = postcard::to_stdvec(&one).unwrap();
        assert_eq!(take_from_bytes::<String>(&bytes, 16 << 20).unwrap().0, one);
    }

    /// Zero-sized elements cost a byte each: a sequence claiming 2^60 of them is refused
    /// once the budget is spent, at once.
    #[test]
    fn zero_sized_elements_are_charged() {
        let mut bytes = Vec::new();
        let mut n: u64 = 1 << 60;
        while n >= 0x80 {
            bytes.push((n as u8) | 0x80);
            n >>= 7;
        }
        bytes.push(n as u8);
        let started = std::time::Instant::now();
        let e = take_from_bytes::<Vec<()>>(&bytes, 1 << 20).unwrap_err();
        assert!(matches!(e, Error::OverBudget(_)), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// Big unit variants, nested sequences and map entries are charged by their size in
    /// memory.
    #[test]
    fn enum_and_map_sizes_are_charged() {
        let dots: Vec<Shape> = (0..10_000).map(|_| Shape::Dot).collect();
        let bytes = postcard::to_stdvec(&dots).unwrap();
        let need = ALLOC + 10_000 * 2 * std::mem::size_of::<Shape>();
        assert!(take_from_bytes::<Vec<Shape>>(&bytes, need).is_ok());
        assert!(take_from_bytes::<Vec<Shape>>(&bytes, need / 2).is_err());
        let m: BTreeMap<u32, Vec<Vec<u8>>> = (0..1000).map(|i| (i, vec![vec![]; 10])).collect();
        let bytes = postcard::to_stdvec(&m).unwrap();
        let entries = ALLOC + 1000 * (2 * (4 + std::mem::size_of::<Vec<Vec<u8>>>()) + ALLOC);
        let inner = 1000 * (ALLOC + 10 * (2 * std::mem::size_of::<Vec<u8>>() + ALLOC));
        assert!(take_from_bytes::<BTreeMap<u32, Vec<Vec<u8>>>>(&bytes, entries + inner).is_ok());
        assert!(take_from_bytes::<BTreeMap<u32, Vec<Vec<u8>>>>(&bytes, entries).is_err());
    }
}
