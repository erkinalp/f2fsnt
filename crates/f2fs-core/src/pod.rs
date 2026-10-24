// SPDX-License-Identifier: GPL-2.0-only
//! Byte-exact little-endian views of on-disk structures.
//!
//! F2FS structures are `__packed` in C: every field is contiguous, there is no
//! padding, and multi-byte scalars are little-endian.  The serialised form is
//! therefore a pure function of the field *declaration order and widths*, which
//! is exactly what the [`on_disk!`] macro encodes.
//!
//! # Why this is not a `transmute`
//!
//! The mirror structs are deliberately **not** `#[repr(C, packed)]` and are
//! never reinterpreted from raw bytes.  Field access goes through [`LeField`],
//! which decodes each field from an explicit offset.  That buys three things:
//!
//! * `unsafe` is not required at all (the workspace forbids it).
//! * The code is correct on big-endian hosts, because the byte order is stated
//!   rather than inherited from the host.
//! * Rust's in-memory layout is irrelevant, so a future rustc cannot silently
//!   change what a "packed" mirror means.
//!
//! [`on_disk!`] also emits [`FIELD_OFFSETS`](on_disk) so tests can assert the
//! serialised offsets against the values verified on real `mkfs.f2fs` images;
//! see `docs/ondisk.md` for that evidence.

/// A value that occupies a fixed number of bytes and is stored little-endian.
pub trait LeField: Sized {
    /// Encoded width in bytes.
    const SIZE: usize;

    /// The all-zero value, as a constant.
    ///
    /// It exists so a caller can have a destination to parse *into* without a by-value temporary:
    /// the on-disk structures are kilobytes wide, and a kernel dispatch handler has a 12 KB stack in
    /// total (see `docs/nt-integration.md`).
    const ZERO: Self;

    /// Decodes a value from the start of `b`.
    ///
    /// # Panics
    /// Panics if `b` is shorter than `Self::SIZE`.
    fn read_le(b: &[u8]) -> Self;

    /// Encodes `self` into the start of `b`.
    ///
    /// # Panics
    /// Panics if `b` is shorter than `Self::SIZE`.
    fn write_le(&self, b: &mut [u8]);
}

macro_rules! le_scalar {
    ($($t:ty),*) => {$(
        impl LeField for $t {
            const SIZE: usize = core::mem::size_of::<$t>();
            const ZERO: Self = 0;

            #[inline]
            fn read_le(b: &[u8]) -> Self {
                let mut a = [0u8; core::mem::size_of::<$t>()];
                a.copy_from_slice(&b[..Self::SIZE]);
                <$t>::from_le_bytes(a)
            }

            #[inline]
            fn write_le(&self, b: &mut [u8]) {
                b[..Self::SIZE].copy_from_slice(&self.to_le_bytes());
            }
        }
    )*};
}

le_scalar!(u8, u16, u32, u64, i8, i16, i32, i64);

impl<T: LeField, const N: usize> LeField for [T; N] {
    const SIZE: usize = T::SIZE * N;
    const ZERO: Self = [T::ZERO; N];

    #[inline]
    fn read_le(b: &[u8]) -> Self {
        core::array::from_fn(|i| T::read_le(&b[i * T::SIZE..]))
    }

    #[inline]
    fn write_le(&self, b: &mut [u8]) {
        for (i, v) in self.iter().enumerate() {
            v.write_le(&mut b[i * T::SIZE..]);
        }
    }
}

/// Builds the `(name, offset)` array by walking the field list and accumulating
/// each field's encoded width.  Internal helper for [`on_disk!`].
macro_rules! field_offsets {
    (@acc [$($done:tt)*], $off:expr, []) => { &[ $($done)* ] };
    (@acc [$($done:tt)*], $off:expr, [ $f:ident : $t:ty ]) => {
        &[ $($done)* (stringify!($f), $off), ]
    };
    // The comma is matched literally rather than as part of a repetition:
    // a `ty` fragment may not be immediately followed by `$(`.
    (@acc [$($done:tt)*], $off:expr,
     [ $f:ident : $t:ty, $($rest:tt)* ]) => {
        $crate::pod::field_offsets!(
            @acc [$($done)* (stringify!($f), $off),],
            $off + <$t as $crate::pod::LeField>::SIZE,
            [ $($rest)* ])
    };
}

// Re-exported so that `on_disk!`, which expands inside other modules, can call
// it by path.  `macro_rules!` name resolution is textual, so an unqualified
// call would only resolve in the module that *invokes* `on_disk!`.
pub(crate) use field_offsets;

/// Declares a mirror of a packed C struct with a byte-exact little-endian codec.
///
/// `read`/`write` walk the fields in declaration order; because every field has
/// an exact encoded width and the C struct is packed, that walk *is* the wire
/// format.  [`Self::FIELD_OFFSETS`] exposes the resulting offsets.
macro_rules! on_disk {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident { $( $f:ident : $t:ty ),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        #[allow(missing_docs)]
        $vis struct $name {
            $(pub $f: $t,)*
        }

        impl $name {
            /// Encoded size in bytes, i.e. `sizeof(struct ...)` in C.
            pub const SIZE: usize = 0 $(+ <$t as $crate::pod::LeField>::SIZE)*;

            /// `(field name, serialised byte offset)` for every field.
            #[allow(clippy::pedantic)]
            pub const FIELD_OFFSETS: &'static [(&'static str, usize)] =
                $crate::pod::field_offsets!(@acc [], 0usize, [ $( $f : $t ),* ]);

            /// The all-zero structure, as a constant.
            ///
            /// A destination to parse into without a by-value temporary -- see [`Self::read_into`].
            pub const ZERO: Self = Self { $( $f: <$t as $crate::pod::LeField>::ZERO ),* };

            /// Decodes into an existing structure, field by field.
            ///
            /// [`Self::read`] returns by value, so a caller reserves a `Self`-sized slot and the value
            /// is copied again along every return edge.  For a 3 KB on-disk structure that is three or
            /// four kilobytes of stack per level of the parse, which is free in a host process and
            /// fatal in a kernel dispatch handler whose whole stack is 12 KB.
            ///
            /// # Panics
            /// Panics if `b.len() < Self::SIZE`.
            #[inline]
            #[allow(unused_mut, unused_assignments)]
            pub fn read_into(b: &[u8], out: &mut Self) {
                let mut off = 0usize;
                $(
                    out.$f = <$t as $crate::pod::LeField>::read_le(&b[off..]);
                    off += <$t as $crate::pod::LeField>::SIZE;
                )*
            }

            /// Decodes the structure from the start of `b`.
            ///
            /// # Panics
            /// Panics if `b.len() < Self::SIZE`.
            #[inline]
            #[allow(unused_mut, unused_assignments)]
            pub fn read(b: &[u8]) -> Self {
                let mut off = 0usize;
                $(
                    let $f = <$t as $crate::pod::LeField>::read_le(&b[off..]);
                    off += <$t as $crate::pod::LeField>::SIZE;
                )*
                Self { $($f,)* }
            }

            /// Encodes the structure into the start of `b`.
            ///
            /// # Panics
            /// Panics if `b.len() < Self::SIZE`.
            #[inline]
            #[allow(unused_mut, unused_assignments)]
            pub fn write(&self, b: &mut [u8]) {
                let mut off = 0usize;
                $(
                    $crate::pod::LeField::write_le(&self.$f, &mut b[off..]);
                    off += <$t as $crate::pod::LeField>::SIZE;
                )*
            }

            /// Encoded offset of one field, by name.
            ///
            /// # Panics
            /// Panics at compile time for an unknown name (`const` evaluation).
            #[must_use]
            pub const fn offset_of_field(name: &str) -> usize {
                let mut i = 0;
                while i < Self::FIELD_OFFSETS.len() {
                    let (n, o) = Self::FIELD_OFFSETS[i];
                    if crate::pod::str_eq(n, name) {
                        return o;
                    }
                    i += 1;
                }
                panic!("no such field")
            }
        }

        impl $crate::pod::LeField for $name {
            const SIZE: usize = $name::SIZE;
            // Spelled out rather than `$name::ZERO`, which would be the same name resolving to
            // itself inside this impl.
            const ZERO: Self = Self { $( $f: <$t as $crate::pod::LeField>::ZERO ),* };

            #[inline]
            fn read_le(b: &[u8]) -> Self {
                $name::read(b)
            }

            #[inline]
            fn write_le(&self, b: &mut [u8]) {
                $name::write(self, b);
            }
        }
    };
}

/// `str` equality usable in `const fn`.
#[must_use]
pub const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) use on_disk;

#[cfg(test)]
mod tests {

    on_disk! {
        /// Deliberately misalignable mirror used to prove there is no padding.
        struct Sample {
            a: u8,
            b: u32,
            c: u8,
            d: u64,
        }
    }

    #[test]
    fn packed_not_aligned_layout() {
        // A `#[repr(C)]` mirror would insert padding here; the codec must not.
        assert_eq!(Sample::SIZE, 1 + 4 + 1 + 8);
        assert_eq!(Sample::offset_of_field("a"), 0);
        assert_eq!(Sample::offset_of_field("b"), 1);
        assert_eq!(Sample::offset_of_field("c"), 5);
        assert_eq!(Sample::offset_of_field("d"), 6);
    }

    #[test]
    fn round_trips_little_endian() {
        let s = Sample { a: 0x11, b: 0x2233_4455, c: 0x66, d: 0x7788_99AA_BBCC_DDEE };
        let mut buf = [0u8; 14];
        s.write(&mut buf);
        assert_eq!(
            buf,
            [0x11, 0x55, 0x44, 0x33, 0x22, 0x66, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0x99, 0x88, 0x77]
        );
        assert_eq!(Sample::read(&buf), s);
    }
}
