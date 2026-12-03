//! Binary payload of a version 2 configure frame.
//!
//! Records write fields in wire order. Counts and unsigned integers use LEB128.
//! Signed integers use zigzag encoding. SHA-256 digests occupy 32 bytes.
//!
//! Each table starts empty. A reference to the next ID defines that entry
//! inline. A lower ID refers to an existing entry. The decoder rejects forward
//! references. This lets the writer emit one buffer in a single pass.
//!
//! For target properties, the first set for each ordered list of names is
//! the template. Later sets store its ID followed by the changed positions
//! and values. The decoder shares unmodified property values and CLI sets.
//!
//! The frame limits the encoded bytes. The reader also limits collection
//! counts and charges decoded allocations, including copies of shared strings.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::Hash;
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::Arc;

use wefti_base::BString;

use super::archive::{MAX_DECODED_BYTES, read_varint, varint_len, write_varint};
use super::frame::MAX_FRAME_BYTES;
use super::region::{OriginKey, PropertyOrigin, RecordedFrame};
use super::replay::ReplayCodecError::Payload;
use super::trace::JournalDigest;

pub(super) type Result<T> = std::result::Result<T, super::replay::ReplayCodecError>;

const MAX_ITEMS: usize = 1 << 20;

pub(super) type Strings = Arc<[Vec<u8>]>;
pub(super) type PropertyPair = (Arc<[u8]>, Arc<[u8]>);
pub(super) type Properties = Arc<[PropertyPair]>;

struct PropertyTemplate<'a> {
    id: u32,
    props: &'a [PropertyPair],
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Writer<'a> {
    bytes: Vec<u8>,
    decoded: usize,
    strings: HashMap<Cow<'a, [u8]>, u32>,
    pub(super) origins: HashMap<OriginKey<'a>, u32>,
    pub(super) frames: HashMap<&'a RecordedFrame, u32>,
    cli_sets: HashMap<&'a [Vec<u8>], u32>,
    property_sets: HashMap<Vec<&'a [u8]>, PropertyTemplate<'a>>,
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    decoded: usize,
    strings: Vec<&'a [u8]>,
    pub(super) origins: Vec<PropertyOrigin>,
    pub(super) frames: Vec<RecordedFrame>,
    cli_sets: Vec<(Strings, usize)>,
    property_sets: Vec<(Properties, usize)>,
}

fn cli_set_bytes(names: &[Vec<u8>]) -> usize {
    names
        .len()
        .saturating_mul(size_of::<Vec<u8>>())
        .saturating_add(
            names
                .iter()
                .fold(0_usize, |acc, name| acc.saturating_add(name.len())),
        )
}

fn property_set_bytes(props: &[PropertyPair]) -> usize {
    props
        .len()
        .saturating_mul(size_of::<PropertyPair>())
        .saturating_add(props.iter().fold(0_usize, |acc, (name, value)| {
            acc.saturating_add(name.len()).saturating_add(value.len())
        }))
}

/// Assign IDs in insertion order. The wire format never depends on hash order.
pub(super) fn intern<T: Eq + Hash>(table: &mut HashMap<T, u32>, key: T) -> Result<(u32, bool)> {
    if let Some(&id) = table.get(&key) {
        return Ok((id, false));
    }
    let id = next_id(table.len())?;
    table.insert(key, id);
    Ok((id, true))
}

fn next_id(len: usize) -> Result<u32> {
    if len >= MAX_ITEMS {
        return Err(Payload);
    }
    u32::try_from(len).map_err(|_| Payload)
}

fn charge(decoded: &mut usize, bytes: usize) -> Result<()> {
    *decoded = decoded.checked_add(bytes).ok_or(Payload)?;
    if *decoded > MAX_DECODED_BYTES {
        return Err(Payload);
    }
    Ok(())
}

impl<'a> Writer<'a> {
    pub(super) fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            ..Self::default()
        }
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.bytes
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        charge(&mut self.decoded, bytes)
    }

    fn reserve(&mut self, count: usize) -> Result<()> {
        if count > (MAX_FRAME_BYTES + super::replay::FRAME_HEADER).saturating_sub(self.bytes.len())
        {
            return Err(Payload);
        }
        Ok(())
    }

    pub(super) fn tag(&mut self, tag: u8) -> Result<()> {
        self.raw(&[tag])
    }

    fn raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.reserve(bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub(super) fn varint(&mut self, value: u64) -> Result<()> {
        self.reserve(varint_len(value))?;
        write_varint(&mut self.bytes, value);
        Ok(())
    }

    pub(super) fn list<T: Wire>(&mut self, items: &'a [T], max: usize) -> Result<()> {
        if items.len() > max {
            return Err(Payload);
        }
        self.charge(size_of::<T>().saturating_mul(items.len()))?;
        self.varint(items.len() as u64)?;
        for item in items {
            item.write(self)?;
        }
        Ok(())
    }

    fn string(&mut self, bytes: Cow<'a, [u8]>) -> Result<()> {
        self.charge(bytes.len())?;
        if let Some(&id) = self.strings.get(bytes.as_ref()) {
            return self.varint(u64::from(id));
        }
        self.charge(size_of::<&[u8]>())?;
        let id = next_id(self.strings.len())?;
        self.varint(u64::from(id))?;
        self.varint(bytes.len() as u64)?;
        self.raw(&bytes)?;
        self.strings.insert(bytes, id);
        Ok(())
    }

    pub(super) fn cli_set(&mut self, names: &'a Strings) -> Result<()> {
        let (id, new) = intern(&mut self.cli_sets, names.as_ref())?;
        self.varint(u64::from(id))?;
        if new {
            self.charge(size_of::<Strings>())?;
            self.list(names, MAX_ITEMS)?;
        } else {
            self.charge(cli_set_bytes(names))?;
        }
        Ok(())
    }

    pub(super) fn properties(&mut self, props: &'a Properties) -> Result<()> {
        if props.len() > MAX_ITEMS {
            return Err(Payload);
        }
        let names: Vec<_> = props.iter().map(|(name, _)| name.as_ref()).collect();
        if let Some(&PropertyTemplate {
            id,
            props: template,
            bytes,
        }) = self.property_sets.get(&names)
        {
            self.varint(u64::from(id))?;
            self.charge(bytes)?;
            let changes = props.iter().zip(template).enumerate().filter_map(
                |(index, ((_, value), (_, default)))| (value != default).then_some((index, value)),
            );
            let count = changes.clone().count();
            self.varint(count as u64)?;
            for (index, value) in changes {
                self.varint(index as u64)?;
                value.write(self)?;
            }
            return Ok(());
        }
        let id = next_id(self.property_sets.len())?;
        self.varint(u64::from(id))?;
        self.charge(size_of::<Properties>())?;
        self.list(props, MAX_ITEMS)?;
        let bytes = property_set_bytes(props);
        self.property_sets
            .insert(names, PropertyTemplate { id, props, bytes });
        Ok(())
    }
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            decoded: 0,
            strings: Vec::new(),
            origins: Vec::new(),
            frames: Vec::new(),
            cli_sets: Vec::new(),
            property_sets: Vec::new(),
        }
    }

    pub(super) fn finish(self) -> Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(Payload)
        }
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        charge(&mut self.decoded, bytes)
    }

    fn raw(&mut self, count: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.bytes.split_at_checked(count).ok_or(Payload)?;
        self.bytes = tail;
        Ok(head)
    }

    fn varint(&mut self) -> Result<u64> {
        read_varint(|| u8::read(self).ok()).ok_or(Payload)
    }

    fn count(&mut self, max: usize, min_bytes: usize) -> Result<usize> {
        let count = usize::read(self)?;
        if count > max || count > self.bytes.len() / min_bytes {
            return Err(Payload);
        }
        Ok(count)
    }

    pub(super) fn list<T: Wire>(&mut self, max: usize) -> Result<Vec<T>> {
        let count = self.count(max, 1)?;
        self.charge(size_of::<T>().saturating_mul(count))?;
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(T::read(self)?);
        }
        Ok(values)
    }

    pub(super) fn reference(&mut self, count: usize) -> Result<Option<usize>> {
        let id = u32::read(self)? as usize;
        match id.cmp(&count) {
            std::cmp::Ordering::Less => Ok(Some(id)),
            std::cmp::Ordering::Equal => {
                next_id(count)?;
                Ok(None)
            }
            std::cmp::Ordering::Greater => Err(Payload),
        }
    }

    fn string(&mut self) -> Result<&'a [u8]> {
        let bytes = if let Some(id) = self.reference(self.strings.len())? {
            *self.strings.get(id).ok_or(Payload)?
        } else {
            let len = usize::read(self)?;
            let bytes = self.raw(len)?;
            self.charge(size_of::<&[u8]>())?;
            self.strings.push(bytes);
            bytes
        };
        self.charge(bytes.len())?;
        Ok(bytes)
    }

    pub(super) fn cli_set(&mut self) -> Result<Strings> {
        if let Some(id) = self.reference(self.cli_sets.len())? {
            let (names, bytes) = self.cli_sets.get(id).cloned().ok_or(Payload)?;
            self.charge(bytes)?;
            return Ok(names);
        }
        self.charge(size_of::<Strings>())?;
        let names: Strings = self.list(MAX_ITEMS)?.into();
        let bytes = cli_set_bytes(&names);
        self.cli_sets.push((names.clone(), bytes));
        Ok(names)
    }

    pub(super) fn properties(&mut self) -> Result<Properties> {
        let Some(id) = self.reference(self.property_sets.len())? else {
            self.charge(size_of::<Properties>())?;
            let props: Properties = self.list(MAX_ITEMS)?.into();
            let bytes = property_set_bytes(&props);
            self.property_sets.push((props.clone(), bytes));
            return Ok(props);
        };
        let (template, bytes) = self.property_sets.get(id).cloned().ok_or(Payload)?;
        self.charge(bytes)?;
        let count = self.count(template.len(), 2)?;
        if count == 0 {
            return Ok(template);
        }
        let mut props = template.to_vec();
        let mut next = 0;
        for _ in 0..count {
            let index = usize::read(self)?;
            if index < next {
                return Err(Payload);
            }
            let (_, value) = props.get_mut(index).ok_or(Payload)?;
            *value = Arc::read(self)?;
            next = index + 1;
        }
        Ok(props.into())
    }
}

pub(super) trait Wire: Sized {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()>;
    fn read(input: &mut Reader<'_>) -> Result<Self>;

    fn write_vec<'a>(items: &'a [Self], out: &mut Writer<'a>) -> Result<()> {
        out.list(items, MAX_ITEMS)
    }

    fn read_vec(input: &mut Reader<'_>) -> Result<Vec<Self>> {
        input.list(MAX_ITEMS)
    }
}

macro_rules! wire_struct {
    ($ty:ty { $($field:ident),+ $(,)? }) => {
        impl $crate::journal::binary::Wire for $ty {
            fn write<'a>(
                &'a self,
                out: &mut $crate::journal::binary::Writer<'a>,
            ) -> $crate::journal::binary::Result<()> {
                $(self.$field.write(out)?;)+
                Ok(())
            }

            fn read(
                input: &mut $crate::journal::binary::Reader<'_>,
            ) -> $crate::journal::binary::Result<Self> {
                Ok(Self { $($field: $crate::journal::binary::Wire::read(input)?),+ })
            }
        }
    };
}

macro_rules! wire_enum {
    ($ty:ty { $($id:literal => $variant:ident $(( $item:ident ))? $({ $($field:ident),+ })?),+ $(,)? }) => {
        impl $crate::journal::binary::Wire for $ty {
            fn write<'a>(
                &'a self,
                out: &mut $crate::journal::binary::Writer<'a>,
            ) -> $crate::journal::binary::Result<()> {
                match self {
                    $(Self::$variant $(( $item ))? $({ $($field),+ })? => {
                        out.tag($id)?;
                        $($item.write(out)?;)?
                        $($($field.write(out)?;)+)?
                        Ok(())
                    })+
                }
            }

            fn read(
                input: &mut $crate::journal::binary::Reader<'_>,
            ) -> $crate::journal::binary::Result<Self> {
                match <u8 as $crate::journal::binary::Wire>::read(input)? {
                    $($id => Ok(Self::$variant
                        $(( $crate::journal::binary::wire_enum!(@read input $item)? ))?
                        $({ $($field: $crate::journal::binary::Wire::read(input)?),+ })?
                    ),)+
                    _ => Err($crate::journal::ReplayCodecError::Payload),
                }
            }
        }
    };
    (@read $input:ident $item:ident) => { $crate::journal::binary::Wire::read($input) };
}

pub(super) use {wire_enum, wire_struct};

impl Wire for u8 {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.raw(&[*self])
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        input.raw(1)?.first().copied().ok_or(Payload)
    }

    fn write_vec<'a>(items: &'a [Self], out: &mut Writer<'a>) -> Result<()> {
        out.string(Cow::Borrowed(items))
    }

    fn read_vec(input: &mut Reader<'_>) -> Result<Vec<Self>> {
        Ok(input.string()?.to_vec())
    }
}

macro_rules! unsigned {
    ($($ty:ty),+) => {$(
        impl Wire for $ty {
            fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
                out.varint(*self as u64)
            }

            fn read(input: &mut Reader<'_>) -> Result<Self> {
                Self::try_from(input.varint()?).map_err(|_| Payload)
            }
        }
    )+};
}

unsigned!(u16, u32, u64, usize);

impl Wire for i64 {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.varint(((*self << 1) ^ (*self >> 63)) as u64)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        let raw = input.varint()?;
        Ok(((raw >> 1) as i64) ^ -((raw & 1) as i64))
    }
}

impl Wire for bool {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.raw(&[u8::from(*self)])
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        match u8::read(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Payload),
        }
    }
}

impl Wire for JournalDigest {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.raw(self.as_bytes())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        Ok(Self::from_bytes(
            input.raw(32)?.try_into().map_err(|_| Payload)?,
        ))
    }
}

impl Wire for String {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.string(Cow::Borrowed(self.as_bytes()))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        Ok(std::str::from_utf8(input.string()?)
            .map_err(|_| Payload)?
            .to_owned())
    }
}

impl Wire for BString {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.string(Cow::Borrowed(self.as_slice()))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        Ok(Self::from(input.string()?))
    }
}

impl Wire for Arc<[u8]> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.string(Cow::Borrowed(self))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        Ok(Self::from(input.string()?))
    }
}

impl Wire for PathBuf {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let mut bytes = Vec::new();
            for unit in self.as_os_str().encode_wide() {
                if bytes.len() == MAX_FRAME_BYTES {
                    return Err(Payload);
                }
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            out.string(Cow::Owned(bytes))
        }
        #[cfg(not(windows))]
        out.string(Cow::Borrowed(self.as_os_str().as_encoded_bytes()))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        let raw = input.string()?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Ok(std::ffi::OsStr::from_bytes(raw).into())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let (units, rest) = raw.as_chunks::<2>();
            if !rest.is_empty() {
                return Err(Payload);
            }
            let wide: Vec<u16> = units.iter().copied().map(u16::from_le_bytes).collect();
            Ok(std::ffi::OsString::from_wide(&wide).into())
        }
        #[cfg(not(any(unix, windows)))]
        Ok(std::str::from_utf8(raw).map_err(|_| Payload)?.into())
    }
}

impl<T: Wire> Wire for Option<T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        out.raw(&[u8::from(self.is_some())])?;
        if let Some(value) = self {
            value.write(out)?;
        }
        Ok(())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        if bool::read(input)? {
            T::read(input).map(Some)
        } else {
            Ok(None)
        }
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        T::write_vec(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        T::read_vec(input)
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
        self.0.write(out)?;
        self.1.write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self> {
        Ok((A::read(input)?, B::read(input)?))
    }
}
