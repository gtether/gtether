//! Structs and methods for identifying resources.
//!
//! The main type in this module is [ResourceId], which can be used to uniquely identify resources.
//! [ResourceId] is simply an index into a global table of string IDs, and as such is extremely
//! cheaply cloneable.

use ouroboros::self_referencing;
use smallvec::SmallVec;
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fmt::{Debug, Display, Formatter};
use std::hash::Hash;
use std::ops::{BitAnd, BitAndAssign, Bound, Deref, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[self_referencing]
struct IdMap {
    data: papaya::HashMap<String, u32, ahash::RandomState>,
    #[borrows(data)]
    #[covariant]
    pin: papaya::HashMapRef<'this, String, u32, ahash::RandomState, papaya::OwnedGuard<'this>>,
}

static IDS: boxcar::Vec<String> = boxcar::Vec::new();
static ID_MAP: LazyLock<IdMap> = LazyLock::new(|| {
    let data = papaya::HashMap::builder()
        .hasher(ahash::RandomState::new())
        .build();
    IdMapBuilder {
        data,
        pin_builder: |data| data.pin_owned(),
    }.build()
});

/// String-based identifier for [Resources][res].
///
/// Internally, this structure simply contains an index into a global table of string IDs. This
/// makes ResourceId extremely cheaply cloneable. However, this global table is never cleaned, and
/// as such can only grow in size. In practice, using something along the lines of 1 million IDs
/// will consume <100MB of memory with reasonable length IDs, so the concern should be theoretical
/// at best. Similarly, the index is stored as u32, meaning there is a maximum of 4.3 billion IDs
/// before a panic is triggered due to overflow; if you manage to reach this limit please let us
/// know how :).
///
/// [res]: super::Resource
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceId(u32);

impl ResourceId {
    /// Get a ResourceId for a given string ID.
    ///
    /// If the string already exists in the global table, this will retrieve the index for it.
    /// Otherwise, the string will be inserted into the global table and the new index will be
    /// yielded.
    ///
    /// ```
    /// use gtether::resource::id::ResourceId;
    ///
    /// let id = ResourceId::new("my-resource-id");
    /// assert_eq!(id.as_str(), "my-resource-id");
    /// ```
    #[inline]
    pub fn new(id: impl AsRef<str>) -> Self {
        let id = id.as_ref();
        let idx = ID_MAP.borrow_pin()
            .get_or_insert_with(id.to_owned(), || {
                IDS.push(id.to_owned())
                    .try_into()
                    .expect("Exceeded u32::MAX ResourceIds")
            });
        Self(*idx)
    }

    /// Get a ResourceId for a given `OsStr` ID.
    ///
    /// Converts the `OsStr` to a `str` [lossily](OsStr::to_string_lossy), and then functions as
    /// [`Self::new()`].
    ///
    /// ```
    /// use gtether::resource::id::ResourceId;
    /// use std::ffi::OsString;
    ///
    /// let id = ResourceId::from_os_str(OsString::from("my-resource-id"));
    /// assert_eq!(id.as_str(), "my-resource-id");
    /// ```
    #[inline]
    pub fn from_os_str(id: impl AsRef<OsStr>) -> Self {
        Self::new(id.as_ref().to_string_lossy())
    }

    /// Looks up the string ID from the global table.
    #[inline]
    pub fn as_str(&self) -> &str {
        &IDS[self.0 as usize]
    }
}

impl Ord for ResourceId {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for ResourceId {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.as_str().partial_cmp(other.as_str())
    }
}

impl AsRef<str> for ResourceId {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Debug for ResourceId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceId")
            .field("idx", &self.0)
            .field("str", &self.as_str())
            .finish()
    }
}

impl Display for ResourceId {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self.as_str(), f)
    }
}

impl From<&ResourceId> for ResourceId {
    #[inline]
    fn from(value: &ResourceId) -> Self { value.clone() }
}

macro_rules! impl_from_str {
    ($str_type:ty) => {
        impl From<$str_type> for ResourceId {
            #[inline]
            fn from(value: $str_type) -> Self {
                Self::new(value)
            }
        }
    };
}

impl_from_str!(String);
impl_from_str!(&String);
impl_from_str!(&str);

macro_rules! impl_from_os_str {
    ($str_type:ty) => {
        impl From<$str_type> for ResourceId {
            #[inline]
            fn from(value: $str_type) -> Self {
                Self::from_os_str(value)
            }
        }
    };
}

impl_from_os_str!(PathBuf);
impl_from_os_str!(&PathBuf);
impl_from_os_str!(&Path);
impl_from_os_str!(OsString);
impl_from_os_str!(&OsString);
impl_from_os_str!(&OsStr);

macro_rules! impl_partial_eq {
    ($rhs:ty) => {
        impl PartialEq<$rhs> for ResourceId {
            #[inline] fn eq(&self, other: &$rhs) -> bool { self.as_str().eq(other) }
            #[inline] fn ne(&self, other: &$rhs) -> bool { self.as_str().ne(other) }
        }
    };
}

impl_partial_eq!(str);
impl_partial_eq!(String);
impl_partial_eq!(OsStr);
impl_partial_eq!(OsString);
impl_partial_eq!(Path);
impl_partial_eq!(PathBuf);

impl PartialEq<&str> for ResourceId {
    #[inline] fn eq(&self, other: &&str) -> bool { self.as_str().eq(*other) }
    #[inline] fn ne(&self, other: &&str) -> bool { self.as_str().ne(*other) }
}

/// Chain of identifiers.
///
/// This struct can be used to identify a resource nested in several layers of collections. For
/// example, given the tree of resources `"a" -> "b" -> "c"`, resource "b" would be identified by
/// the chain of IDs `["a", "b"]` (or represented as "a/b" using [ResourceIdChain]'s Display trait).
///
/// Additionally, this struct can be viewed as a "slice" via [ResourceIdSlice]. This is similar to
/// the relationship between `String` and `str`, and [ResourceIdSlice] provides several slice-based
/// methods specific to it.
#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceIdChain(SmallVec<[ResourceId; 4]>);

impl ResourceIdChain {
    /// Create a new chain ID.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let id = ResourceIdChain::new("my-source");
    /// assert_eq!(id, ["my-source"]);
    /// ```
    #[inline]
    pub fn new(id: impl Into<ResourceId>) -> Self {
        let mut buf = SmallVec::new();
        buf.push(id.into());
        Self(buf)
    }

    /// Add a parent ID to this chain ID.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let mut id = ResourceIdChain::new("base");
    /// id.push_parent("parent");
    /// assert_eq!(id, ["parent", "base"]);
    /// ```
    #[inline]
    pub fn push_parent(&mut self, id: impl Into<ResourceId>) {
        self.0.insert(0, id.into());
    }

    /// Add a child ID to this chain ID.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let mut id = ResourceIdChain::new("base");
    /// id.push_child("child");
    /// assert_eq!(id, ["base", "child"]);
    /// ```
    #[inline]
    pub fn push_child(&mut self, id: impl Into<ResourceId>) {
        self.0.push(id.into())
    }
}

impl<I: Into<ResourceId>> FromIterator<I> for ResourceIdChain {
    #[inline]
    fn from_iter<T: IntoIterator<Item=I>>(iter: T) -> Self {
        Self(SmallVec::from_iter(iter.into_iter().map(Into::into)))
    }
}

impl Borrow<ResourceIdSlice> for ResourceIdChain {
    #[inline]
    fn borrow(&self) -> &ResourceIdSlice {
        ResourceIdSlice::from_slice(self.0.as_ref())
    }
}

impl AsRef<ResourceIdSlice> for ResourceIdChain {
    #[inline(always)]
    fn as_ref(&self) -> &ResourceIdSlice {
        self.borrow()
    }
}

impl Deref for ResourceIdChain {
    type Target = ResourceIdSlice;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.borrow()
    }
}

impl Display for ResourceIdChain {
    #[inline(always)]
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self.as_ref(), f)
    }
}

/// Read-only slice of a [`ResourceIdChain`].
///
/// This struct is to [`ResourceIdChain`] what `str` is to `String`.
#[repr(transparent)]
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ResourceIdSlice([ResourceId]);

impl ResourceIdSlice {
    #[inline]
    fn from_slice(slice: &[ResourceId]) -> &Self {
        unsafe {
            &*(slice as *const [ResourceId] as *const ResourceIdSlice)
        }
    }

    /// Get the very top-level parent ID, if it exists.
    ///
    /// If the slice is empty or only contains one ID, it is considered to have no parents and this
    /// will return `None`.
    ///
    /// ```
    /// use gtether::resource::id::{ResourceId, ResourceIdChain};
    ///
    /// let id = ResourceIdChain::from_iter(["parent", "child"]);
    /// assert_eq!(id.top_parent(), Some(ResourceId::new("parent")));
    ///
    /// let id = ResourceIdChain::from_iter(["single"]);
    /// assert_eq!(id.top_parent(), None);
    ///
    /// let id = ResourceIdChain::default();
    /// assert_eq!(id.top_parent(), None);
    /// ```
    #[inline]
    pub fn top_parent(&self) -> Option<ResourceId> {
        if self.0.len() > 1 {
            Some(self.0[0])
        } else {
            None
        }
    }

    /// Get a sub-slice of all parent IDs.
    ///
    /// If the slice is empty or only contains one ID, it is considered to have no parents and this
    /// will return an empty slice.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let id = ResourceIdChain::from_iter(["a", "b", "c"]);
    /// assert_eq!(*id.parents(), ["a", "b"]);
    ///
    /// let id = ResourceIdChain::from_iter(["single"]);
    /// assert!(id.parents().is_empty());
    ///
    /// let id = ResourceIdChain::default();
    /// assert!(id.parents().is_empty());
    /// ```
    #[inline]
    pub fn parents(&self) -> &Self {
        Self::from_slice(&self.0[0..self.0.len().saturating_sub(1)])
    }

    /// Get the final child ID.
    ///
    /// If the slice is empty, this will return `None`, otherwise it will return the ID at the end
    /// of the chain.
    ///
    /// ```
    /// use gtether::resource::id::{ResourceId, ResourceIdChain};
    ///
    /// let id = ResourceIdChain::from_iter(["parent", "child"]);
    /// assert_eq!(id.child(), Some(ResourceId::new("child")));
    ///
    /// let id = ResourceIdChain::from_iter(["single"]);
    /// assert_eq!(id.child(), Some(ResourceId::new("single")));
    ///
    /// let id = ResourceIdChain::default();
    /// assert_eq!(id.child(), None);
    /// ```
    #[inline]
    pub fn child(&self) -> Option<ResourceId> {
        if !self.0.is_empty() {
            Some(self.0[self.len() - 1])
        } else {
            None
        }
    }

    /// Get a sub-slice of all IDs except the top-level parent ID.
    ///
    /// This method effectively delves one layer down into the chain, stripping away the first
    /// layer.
    ///
    /// If the slice is empty, this will yield another empty slice.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let id = ResourceIdChain::from_iter(["a", "b", "c"]);
    /// assert_eq!(*id.strip_one(), ["b", "c"]);
    ///
    /// let id = ResourceIdChain::from_iter(["single"]);
    /// assert!(id.strip_one().is_empty());
    ///
    /// let id = ResourceIdChain::default();
    /// assert!(id.strip_one().is_empty());
    /// ```
    #[inline]
    pub fn strip_one(&self) -> &Self {
        if self.0.len() > 1 {
            ResourceIdSlice::from_slice(&self.0[1..])
        } else {
            ResourceIdSlice::from_slice(&self.0[0..0])
        }
    }

    /// Get a sub-slice where the final child ID matches the given condition.
    ///
    /// This method effectively unwinds the chain from last child until the end of the chain matches
    /// the given condition function.
    ///
    /// If no IDs match the condition function, returns `None`.
    ///
    /// ```
    /// use gtether::resource::id::ResourceIdChain;
    ///
    /// let id_chain = ResourceIdChain::from_iter(["base", "layer-x", "child"]);
    /// let sub_slice = id_chain.unwind_until(|id| id.as_str().starts_with("layer"))
    ///     .expect("sub-slice should be found");
    /// assert_eq!(*sub_slice, ["base", "layer-x"]);
    /// assert_eq!(id_chain.unwind_until(|id| id.as_str() == "not-found"), None);
    ///
    /// let id_chain = ResourceIdChain::default();
    /// assert_eq!(id_chain.unwind_until(|_| true), None);
    /// ```
    pub fn unwind_until<F>(&self, mut f: F) -> Option<&ResourceIdSlice>
    where
        F: FnMut(ResourceId) -> bool,
    {
        for idx in (0..self.0.len()).rev() {
            if f(self.0[idx]) {
                return Some(ResourceIdSlice::from_slice(&self.0[..=idx]))
            }
        }
        None
    }
}

impl ToOwned for ResourceIdSlice {
    type Owned = ResourceIdChain;

    #[inline]
    fn to_owned(&self) -> Self::Owned {
        ResourceIdChain(SmallVec::from_slice(&self.0))
    }
}

impl Deref for ResourceIdSlice {
    type Target = [ResourceId];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for ResourceIdSlice {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let last_idx = self.0.len() - 1;
        for i in 0..last_idx {
            write!(f, "{}/", self.0[i])?;
        }
        write!(f, "{}", self.0[last_idx])
    }
}

macro_rules! impl_slice_partial_eq {
    ([$($vars:tt)*] $lhs:ty, $rhs:ty) => {
        impl<T, $($vars)*> PartialEq<$rhs> for $lhs
        where
            ResourceId: PartialEq<T>
        {
            #[inline] fn eq(&self, other: &$rhs) -> bool { self.0[..] == other[..] }
            #[inline] fn ne(&self, other: &$rhs) -> bool { self.0[..] != other[..] }
        }
    };
}

impl_slice_partial_eq!([] ResourceIdSlice, [T]);
impl_slice_partial_eq!([] ResourceIdSlice, &[T]);
impl_slice_partial_eq!([] ResourceIdSlice, &mut [T]);
impl_slice_partial_eq!([const N: usize] ResourceIdSlice, [T; N]);
impl_slice_partial_eq!([const N: usize] ResourceIdSlice, &[T; N]);
impl_slice_partial_eq!([] ResourceIdChain, [T]);
impl_slice_partial_eq!([] ResourceIdChain, &[T]);
impl_slice_partial_eq!([] ResourceIdChain, &mut [T]);
impl_slice_partial_eq!([const N: usize] ResourceIdChain, [T; N]);
impl_slice_partial_eq!([const N: usize] ResourceIdChain, &[T; N]);

impl PartialEq<ResourceIdSlice> for ResourceIdChain {
    #[inline] fn eq(&self, other: &ResourceIdSlice) -> bool { self.0.as_slice().eq(&other.0) }
    #[inline] fn ne(&self, other: &ResourceIdSlice) -> bool { self.0.as_slice().ne(&other.0) }
}

impl PartialEq<ResourceIdChain> for ResourceIdSlice {
    #[inline] fn eq(&self, other: &ResourceIdChain) -> bool { self.0.eq(other.0.as_slice()) }
    #[inline] fn ne(&self, other: &ResourceIdChain) -> bool { self.0.ne(other.0.as_slice()) }
}

/// Trait describing collections that can be indexed in order by [resource IDs](ResourceId).
///
/// The order that the collection is indexed is collection-dependant, and not dictated by this
/// trait, but the order should be consistent.
pub trait ResourceIdIndexed {
    /// Type of items this collection stores.
    type Item;

    /// Get the indexed position of an entry, keyed by resource ID.
    ///
    /// If there is no entry for the given resource ID, returns `None`.
    ///
    /// ```
    /// use gtether::resource::id::{ResourceId, ResourceIdIndexed};
    /// use ordermap::OrderMap;
    ///
    /// let collection = OrderMap::<_, _>::from_iter([
    ///     (ResourceId::from("a"), String::from("value-a")),
    ///     (ResourceId::from("b"), String::from("value-b")),
    ///     (ResourceId::from("c"), String::from("value-c")),
    /// ]);
    ///
    /// assert_eq!(collection.get_index_by_resource_id(ResourceId::from("a")), Some(0));
    /// assert_eq!(collection.get_index_by_resource_id(ResourceId::from("c")), Some(2));
    /// assert_eq!(collection.get_index_by_resource_id(ResourceId::from("other")), None);
    /// ```
    fn get_index_by_resource_id(&self, id: ResourceId) -> Option<usize>;

    /// Get the `(ID, value)` pair at the given indexed position.
    ///
    /// If the indexed position is out of bounds for the collection, returns `None`.
    ///
    /// ```
    /// use gtether::resource::id::{ResourceId, ResourceIdIndexed};
    /// use ordermap::OrderMap;
    ///
    /// let collection = OrderMap::<_, _>::from_iter([
    ///     (ResourceId::from("a"), String::from("value-a")),
    ///     (ResourceId::from("b"), String::from("value-b")),
    ///     (ResourceId::from("c"), String::from("value-c")),
    /// ]);
    ///
    /// assert_eq!(collection.get_resource_by_index(0), Some((ResourceId::from("a"), &String::from("value-a"))));
    /// assert_eq!(collection.get_resource_by_index(2), Some((ResourceId::from("c"), &String::from("value-c"))));
    /// assert_eq!(collection.get_resource_by_index(42), None);
    /// ```
    fn get_resource_by_index(&self, idx: usize) -> Option<(ResourceId, &Self::Item)>;
}

fn id_bounds_to_usize(
    indexed: &impl ResourceIdIndexed,
    bounds: impl RangeBounds<ResourceId>,
) -> Result<(Option<usize>, Option<usize>), ResourceIdIndexedError> {
    let start = match bounds.start_bound() {
        Bound::Unbounded => None,
        Bound::Included(id) => Some(indexed.get_index_by_resource_id(*id)
            .ok_or(ResourceIdIndexedError::LowerOutOfBounds(*id))?),
        Bound::Excluded(id) => Some(indexed.get_index_by_resource_id(*id)
            .ok_or(ResourceIdIndexedError::LowerOutOfBounds(*id))?
            .saturating_add(1)),
    };

    let end = match bounds.end_bound() {
        Bound::Unbounded => None,
        Bound::Included(id) => Some(indexed.get_index_by_resource_id(*id)
            .ok_or(ResourceIdIndexedError::UpperOutOfBounds(*id))?
            .saturating_add(1)),
        Bound::Excluded(id) => Some(indexed.get_index_by_resource_id(*id)
            .ok_or(ResourceIdIndexedError::UpperOutOfBounds(*id))?),
    };

    Ok((start, end))
}

fn unwrap_usize_bounds_inclusive(bounds: impl RangeBounds<usize>) -> (Option<usize>, Option<usize>) {
    let start = match bounds.start_bound() {
        Bound::Unbounded => None,
        Bound::Included(idx) => Some(*idx),
        Bound::Excluded(idx) => Some(idx.saturating_add(1)),
    };

    let end = match bounds.end_bound() {
        Bound::Unbounded => None,
        Bound::Included(idx) => Some(*idx),
        Bound::Excluded(idx) => Some(idx.saturating_sub(1)),
    };

    (start, end)
}

/// Extension trait for [ResourceIdIndexed].
///
/// Provides additional functionality for any types that implement [ResourceIdIndexed].
///
/// Should not be directly implemented; instead implement [ResourceIdIndexed].
pub trait ResourceIdIndexedExt: ResourceIdIndexed {
    /// Iterate over a range of values specified by resource IDs.
    ///
    /// Order and exactly what values are yielded are defined by the specific implementation of
    /// [ResourceIdIndexed].
    ///
    /// ```
    /// use gtether::resource::id::{ResourceId, ResourceIdIndexedExt};
    /// use ordermap::OrderMap;
    ///
    /// let a = ResourceId::from("a");
    /// let b = ResourceId::from("b");
    /// let c = ResourceId::from("c");
    /// let d = ResourceId::from("d");
    ///
    /// let collection = OrderMap::<_, _>::from_iter([
    ///     (b, String::from("value-b")),
    ///     (c, String::from("value-c")),
    ///     (a, String::from("value-a")),
    ///     (d, String::from("value-d")),
    /// ]);
    ///
    /// assert_eq!(
    ///     collection.iter_id_range(c..d)
    ///         .expect("range should be within bounds")
    ///         .map(|(idx, id, value)| (idx, id, &**value))
    ///         .collect::<Vec<_>>(),
    ///     [
    ///         (1, c, "value-c"),
    ///         (2, a, "value-a"),
    ///     ],
    /// );
    ///
    /// assert_eq!(
    ///     collection.iter_id_range(..=a)
    ///         .expect("range should be within bounds")
    ///         .map(|(idx, id, value)| (idx, id, &**value))
    ///         .collect::<Vec<_>>(),
    ///     [
    ///         (0, b, "value-b"),
    ///         (1, c, "value-c"),
    ///         (2, a, "value-a"),
    ///     ],
    /// );
    ///
    /// assert_eq!(
    ///     collection.iter_id_range(a..)
    ///         .expect("range should be within bounds")
    ///         .map(|(idx, id, value)| (idx, id, &**value))
    ///         .collect::<Vec<_>>(),
    ///     [
    ///         (2, a, "value-a"),
    ///         (3, d, "value-d"),
    ///     ],
    /// );
    /// ```
    fn iter_id_range<R>(
        &self,
        bounds: R,
    ) -> Result<ResourceIdIndexedIter<'_, Self>, ResourceIdIndexedError>
    where
        R: RangeBounds<ResourceId>,
        Self: Sized,
    {
        let (start, end) = id_bounds_to_usize(self, bounds)?;
        Ok(ResourceIdIndexedIter {
            indexed: self,
            start_idx: start.unwrap_or(usize::MIN),
            end_idx: end.unwrap_or(usize::MAX),
        })
    }

    /// Iterate over a range of values specified by the resource ID selection.
    ///
    /// Returned iterator will also yield the sub-selection that is appropriate for each value, in
    /// order to continue iterating through nested values.
    ///
    /// ```
    /// use gtether::resource::id::{
    ///     ResourceId,
    ///     ResourceIdChain,
    ///     ResourceIdIndexedExt,
    ///     ResourceIdSelection,
    ///     ResourceIdSelectSlice,
    /// };
    /// use ordermap::OrderMap;
    ///
    /// let a = ResourceId::from("a");
    /// let b = ResourceId::from("b");
    /// let c = ResourceId::from("c");
    ///
    /// let mut nested = OrderMap::new();
    /// for k_layer_1 in [a, b, c] {
    ///     let mut layer_2 = OrderMap::new();
    ///     for k_layer_2 in [a, b, c] {
    ///         let layer_3 = OrderMap::<_, _>::from_iter([
    ///             (a, String::from("value-a")),
    ///             (b, String::from("value-b")),
    ///             (c, String::from("value-c")),
    ///         ]);
    ///         layer_2.insert(k_layer_2, layer_3);
    ///     }
    ///     nested.insert(k_layer_1, layer_2);
    /// }
    ///
    /// fn nested_iter(
    ///     nested: &OrderMap<ResourceId, OrderMap<ResourceId, OrderMap<ResourceId, String>>>,
    ///     select: ResourceIdSelectSlice,
    /// ) -> impl Iterator<Item=ResourceIdChain> {
    ///     nested.iter_id_select(select).unwrap().map(move |(sub_select, _, id_1, layer_2)| {
    ///         layer_2.iter_id_select(sub_select).unwrap().map(move |(sub_select, _, id_2, layer_3)| {
    ///             layer_3.iter_id_select(sub_select).unwrap().map(move |(_, _, id_3, value)| {
    ///                 ResourceIdChain::from_iter([id_1, id_2, id_3, value.into()])
    ///             })
    ///         }).flatten()
    ///     }).flatten()
    /// }
    ///
    /// let start = ResourceIdChain::from_iter([b, a, b]);
    /// let end = ResourceIdChain::from_iter([b, c, b]);
    /// let selection = ResourceIdSelection::from(start..end);
    /// let mut ids = nested_iter(&nested, selection.to_slice());
    ///
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, a, b, "value-b".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, a, c, "value-c".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, b, a, "value-a".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, b, b, "value-b".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, b, c, "value-c".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([b, c, a, "value-a".into()])));
    /// assert_eq!(ids.next(), None);
    ///
    /// let start_1 = ResourceIdChain::from_iter([a, b]);
    /// let end_1 = ResourceIdChain::from_iter([a, c, c]);
    /// let end_2 = ResourceIdChain::from_iter([a, b, c]);
    /// let selection = ResourceIdSelection::from(start_1..end_1) & ResourceIdSelection::from(..=end_2);
    /// let mut ids = nested_iter(&nested, selection.to_slice());
    ///
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([a, b, a, "value-a".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([a, b, b, "value-b".into()])));
    /// assert_eq!(ids.next(), Some(ResourceIdChain::from_iter([a, b, c, "value-c".into()])));
    /// assert_eq!(ids.next(), None);
    /// ```
    fn iter_id_select<'sel>(
        &self,
        select: ResourceIdSelectSlice<'sel>,
    ) -> Result<ResourceIdSelectIndexedIter<'_, 'sel, Self>, ResourceIdIndexedError>
    where
        Self: Sized,
    {
        let (bounds, sub_select) = select.strip_one_indexed(self)?;
        let (start_idx, end_idx) = unwrap_usize_bounds_inclusive(bounds);

        let indexed_iter = ResourceIdIndexedIter {
            indexed: self,
            start_idx: start_idx.unwrap_or(usize::MIN),
            end_idx: end_idx.map(|idx| idx.saturating_add(1)).unwrap_or(usize::MAX),
        };

        Ok(ResourceIdSelectIndexedIter {
            select: sub_select,
            indexed_iter,
            start_idx,
            end_idx,
        })
    }
}

impl<I: ResourceIdIndexed + ?Sized> ResourceIdIndexedExt for I {}

impl<V, S: std::hash::BuildHasher> ResourceIdIndexed for ordermap::OrderMap<ResourceId, V, S> {
    type Item = V;

    #[inline]
    fn get_index_by_resource_id(&self, id: ResourceId) -> Option<usize> {
        self.get_index_of(&id)
    }

    #[inline]
    fn get_resource_by_index(&self, idx: usize) -> Option<(ResourceId, &Self::Item)> {
        self.get_index(idx).map(|(k, v)| (*k, v))
    }
}

/// Error that occurs when trying to index by a range of resource IDs.
#[derive(thiserror::Error, Debug)]
pub enum ResourceIdIndexedError {
    /// The lower range bound was outside the size of the collection.
    #[error("lower ID '{0}' was out of bounds")]
    LowerOutOfBounds(ResourceId),
    /// The upper range bound was outside the size of the collection.
    #[error("upper ID '{0}' was out of bounds")]
    UpperOutOfBounds(ResourceId),
}

/// Iterator for [`ResourceIdIndexedExt::iter_id_range()`].
pub struct ResourceIdIndexedIter<'i, I> {
    indexed: &'i I,
    start_idx: usize,
    end_idx: usize,
}

impl<'i, I: ResourceIdIndexed> Iterator for ResourceIdIndexedIter<'i, I> {
    type Item = (usize, ResourceId, &'i I::Item);

    fn next(&mut self) -> Option<Self::Item> {
        if self.start_idx < self.end_idx {
            let idx = self.start_idx;
            let (id, value) = self.indexed.get_resource_by_index(idx)?;
            self.start_idx += 1;
            Some((idx, id, value))
        } else {
            None
        }
    }
}

impl<'i, I: ResourceIdIndexed> DoubleEndedIterator for ResourceIdIndexedIter<'i, I> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.start_idx < self.end_idx {
            let idx = self.end_idx - 1;
            let (id, value) = self.indexed.get_resource_by_index(idx)?;
            self.end_idx -= 1;
            Some((idx, id, value))
        } else {
            None
        }
    }
}

/// A selection of a nested collection, using [chain](ResourceIdChain) resource IDs as the bounds.
///
/// This is effectively a [`RangeBounds`] of [`ResourceIdChain`], and can be used to index data from
/// a nested set of [indexed](ResourceIdIndexed) collections.
///
/// Selections can also be "and"-ed together, to produce more narrow selections.
///
/// Additionally, this struct can be viewed as a "slice" via [`ResourceIdSelectSlice`]. Unlike
/// normal `Borrow`/`AsRef` relationships, however, the slice cannot be implicitly transmuted from
/// a borrowed [`ResourceIdSelection`]. This means it cannot be de-referenced either, so manually
/// slice conversion will be necessary.
#[derive(Debug, Clone)]
pub struct ResourceIdSelection {
    start: Vec<Bound<ResourceIdChain>>,
    end: Vec<Bound<ResourceIdChain>>,
}

impl ResourceIdSelection {
    /// Create a selection from a single ID chain.
    ///
    /// Can also use [`ResourceIdSelection::from()`].
    #[inline]
    pub fn exact(id_chain: ResourceIdChain) -> Self {
        Self {
            start: vec![Bound::Included(id_chain.clone())],
            end: vec![Bound::Included(id_chain)],
        }
    }

    /// Create a selection from an ID chain range.
    ///
    /// Can also use [`ResourceIdSelection::from()`].
    #[inline]
    pub fn from_range(range: impl RangeBounds<ResourceIdChain>) -> Self {
        Self {
            start: vec![range.start_bound().cloned()],
            end: vec![range.end_bound().cloned()],
        }
    }

    /// Create a completely unbounded selection.
    ///
    /// Synonymous with `..`.
    #[inline]
    pub fn all() -> Self {
        Self::from_range(..)
    }

    /// Add another selection to this selection.
    ///
    /// When adding selections, the operation is treated as an "and" operation, meaning the
    /// resulting iteration using this composite selection will only yield values that match all
    /// selections.
    ///
    /// Can also use `&` or `&=` operators.
    pub fn extend(&mut self, other: Self) {
        fn is_not_unbounded(bound: &Bound<ResourceIdChain>) -> bool { *bound != Bound::Unbounded }
        fn is_unbounded_mut(bound: &mut Bound<ResourceIdChain>) -> bool { *bound == Bound::Unbounded }

        self.start
            .extract_if(.., is_unbounded_mut)
            .for_each(drop);
        self.end
            .extract_if(.., is_unbounded_mut)
            .for_each(drop);

        self.start.extend(other.start.into_iter().filter(is_not_unbounded));
        self.end.extend(other.end.into_iter().filter(is_not_unbounded));

        if self.start.is_empty() {
            self.start.push(Bound::Unbounded);
        }
        if self.end.is_empty() {
            self.end.push(Bound::Unbounded);
        }
    }

    /// Create a [slice reference](ResourceIdSelectSlice).
    #[inline]
    pub fn to_slice(&self) -> ResourceIdSelectSlice<'_> {
        ResourceIdSelectSlice {
            start: self.start.iter()
                .map(|bound| bound.as_ref().map(AsRef::as_ref))
                .collect(),
            end: self.end.iter()
                .map(|bound| bound.as_ref().map(AsRef::as_ref))
                .collect(),
        }
    }
}

impl From<ResourceIdChain> for ResourceIdSelection {
    #[inline(always)]
    fn from(id_chain: ResourceIdChain) -> Self {
        Self::exact(id_chain)
    }
}

impl<R: RangeBounds<ResourceIdChain>> From<R> for ResourceIdSelection {
    #[inline(always)]
    fn from(range: R) -> Self {
        Self::from_range(range)
    }
}

impl<'a> From<&'a ResourceIdSelection> for ResourceIdSelectSlice<'a> {
    #[inline(always)]
    fn from(selection: &'a ResourceIdSelection) -> Self {
        selection.to_slice()
    }
}

impl<O: Into<ResourceIdSelection>> BitAnd<O> for ResourceIdSelection {
    type Output = Self;

    #[inline(always)]
    fn bitand(mut self, rhs: O) -> Self::Output {
        self.extend(rhs.into());
        self
    }
}

impl<O: Into<ResourceIdSelection>> BitAndAssign<O> for ResourceIdSelection {
    #[inline(always)]
    fn bitand_assign(&mut self, rhs: O) {
        self.extend(rhs.into());
    }
}

/// Read-only slice of a [`ResourceIdSelection`].
///
/// This struct is to [`ResourceIdSelection`] what `str` is to `String`, with the exception that
/// [`AsRef`] cannot be properly implemented, because this slice cannot be cheaply transmuted from
/// [`ResourceIdSelection`]. Instead, this slice acts as a separate struct which contains cheap
/// references to components of [`ResourceIdSelection`], allowing this slice struct to be cheaply
/// cloneable itself.
#[derive(Debug, Clone)]
pub struct ResourceIdSelectSlice<'a> {
    // SmallVecs with a size of 2 bounds here have an inline size similar to their heap size, which
    // means for the common case of there being 2 or fewer bounds, this struct is entirely inline
    // and simpler to clone.
    start: SmallVec<[Bound<&'a ResourceIdSlice>; 2]>,
    end: SmallVec<[Bound<&'a ResourceIdSlice>; 2]>,
}

impl<'a> ResourceIdSelectSlice<'a> {
    /// Convert from a slice reference to an [owned selection](ResourceIdSelection).
    #[inline]
    pub fn to_selection(&self) -> ResourceIdSelection {
        ResourceIdSelection {
            start: self.start.iter().cloned()
                .map(|bound| bound.map(ResourceIdSlice::to_owned))
                .collect(),
            end: self.end.iter().cloned()
                .map(|bound| bound.map(ResourceIdSlice::to_owned))
                .collect(),
        }
    }

    fn resolve_bound(
        indexed: &impl ResourceIdIndexed,
        bounds_list: &SmallVec<[Bound<&'a ResourceIdSlice>; 2]>,
        lower: bool,
    ) -> Result<(Bound<usize>, SmallVec<[Bound<&'a ResourceIdSlice>; 2]>), ResourceIdIndexedError> {
        let mut final_idx = None;
        let mut final_bounds = SmallVec::<[Bound<&'a ResourceIdSlice>; 2]>::new();
        for bound in bounds_list {
            let (idx, bound) = match bound {
                Bound::Unbounded => continue,
                Bound::Included(slice) => match slice.first() {
                    Some(id) => {
                        let idx = indexed.get_index_by_resource_id(*id)
                            .ok_or_else(|| if lower {
                                ResourceIdIndexedError::LowerOutOfBounds(*id)
                            } else {
                                ResourceIdIndexedError::UpperOutOfBounds(*id)
                            })?;
                        (idx, Bound::Included(slice.strip_one()))
                    },
                    None => continue,
                },
                Bound::Excluded(slice) => match slice.first() {
                    Some(id) => {
                        let idx = indexed.get_index_by_resource_id(*id)
                            .ok_or_else(|| if lower {
                                ResourceIdIndexedError::LowerOutOfBounds(*id)
                            } else {
                                ResourceIdIndexedError::UpperOutOfBounds(*id)
                            })?;
                        if slice.len() > 1 {
                            // Only final item of chain should actually be treated as excluded
                            (idx, Bound::Excluded(slice.strip_one()))
                        } else {
                            if lower {
                                (idx.saturating_add(1), Bound::Excluded(slice.strip_one()))
                            } else {
                                (idx.saturating_sub(1), Bound::Excluded(slice.strip_one()))
                            }
                        }
                    },
                    None => continue,
                }
            };

            if let Some(final_idx) = &mut final_idx {
                if (lower && idx > *final_idx) || (!lower && idx < *final_idx) {
                    *final_idx = idx;
                    final_bounds.clear();
                    final_bounds.push(bound);
                } else if idx == *final_idx {
                    final_bounds.push(bound);
                }
            } else {
                final_idx = Some(idx);
                final_bounds.clear();
                final_bounds.push(bound);
            }
        }

        let idx_bound = match final_idx {
            Some(final_idx) => Bound::Included(final_idx),
            None => Bound::Unbounded,
        };

        Ok((idx_bound, final_bounds))
    }

    /// Index and strip the first layer of this selection.
    ///
    /// This method indexes into an [indexed collection](ResourceIdIndexed), and yields the
    /// resulting `usize` bounds (effectively a [`RangeBounds<usize>`]) plus this selection with
    /// the first layer stripped away.
    ///
    /// Repeated use of this method allows for the indexing of an entire nested collection, layer
    /// by layer. Normally, this method is used via [`ResourceIdIndexedExt::iter_id_select()`], but
    /// it can instead be directly used if alternative behavior is required.
    pub fn strip_one_indexed(
        self,
        indexed: &impl ResourceIdIndexed,
    ) -> Result<((Bound<usize>, Bound<usize>), Self), ResourceIdIndexedError> {
        let (start_idx, start_bounds) = Self::resolve_bound(indexed, &self.start, true)?;
        let (end_idx, end_bounds) = Self::resolve_bound(indexed, &self.end, false)?;

        let select = Self {
            start: start_bounds,
            end: end_bounds,
        };

        Ok(((start_idx, end_idx), select))
    }
}

/// Iterator for [`ResourceIdIndexedExt::iter_id_select()`].
pub struct ResourceIdSelectIndexedIter<'a, 'sel, I> {
    select: ResourceIdSelectSlice<'sel>,
    indexed_iter: ResourceIdIndexedIter<'a, I>,
    start_idx: Option<usize>,
    end_idx: Option<usize>,
}

impl<'a, 'sel, I> ResourceIdSelectIndexedIter<'a, 'sel, I> {
    fn sub_select(&self, idx: usize) -> ResourceIdSelectSlice<'sel> {
        let sub_start = if Some(idx) == self.start_idx {
            self.select.start.clone()
        } else {
            SmallVec::new()
        };

        let sub_end = if Some(idx) == self.end_idx {
            self.select.end.clone()
        } else {
            SmallVec::new()
        };

        ResourceIdSelectSlice {
            start: sub_start,
            end: sub_end,
        }
    }
}

impl<'a, 'sel, I> Iterator for ResourceIdSelectIndexedIter<'a, 'sel, I>
where
    I: ResourceIdIndexed,
{
    type Item = (ResourceIdSelectSlice<'sel>, usize, ResourceId, &'a I::Item);

    fn next(&mut self) -> Option<Self::Item> {
        let (idx, id, value) = self.indexed_iter.next()?;
        let sub_select = self.sub_select(idx);
        Some((sub_select, idx, id, value))
    }
}

impl<'a, 'sel, I> DoubleEndedIterator for ResourceIdSelectIndexedIter<'a, 'sel, I>
where
    I: ResourceIdIndexed,
{
    fn next_back(&mut self) -> Option<Self::Item> {
        let (idx, id, value) = self.indexed_iter.next_back()?;
        let sub_select = self.sub_select(idx);
        Some((sub_select, idx, id, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ordermap::OrderMap;
    use rstest::{fixture, rstest};

    #[derive(Debug, Clone, Copy)]
    struct AbcIds {
        pub a: ResourceId,
        pub b: ResourceId,
        pub c: ResourceId,
    }

    impl IntoIterator for AbcIds {
        type Item = ResourceId;
        type IntoIter = <Vec<ResourceId> as IntoIterator>::IntoIter;

        fn into_iter(self) -> Self::IntoIter {
            vec![self.a, self.b, self.c].into_iter()
        }
    }

    #[fixture]
    fn abc_ids() -> AbcIds {
        AbcIds {
            a: ResourceId::from("a"),
            b: ResourceId::from("b"),
            c: ResourceId::from("c"),
        }
    }

    type NestedOrderMap = OrderMap<ResourceId, OrderMap<ResourceId, OrderMap<ResourceId, String>>>;

    #[fixture]
    fn nested_order_map(abc_ids: AbcIds) -> NestedOrderMap {
        let mut layer_1 = OrderMap::new();
        for id_layer_1 in abc_ids {
            let mut layer_2 = OrderMap::new();
            for id_layer_2 in abc_ids {
                let layer_3 = abc_ids.into_iter()
                    .map(|id| (id, format!("value-{id}")))
                    .collect::<OrderMap<_, _>>();
                layer_2.insert(id_layer_2, layer_3);
            }
            layer_1.insert(id_layer_1, layer_2);
        }
        layer_1
    }

    fn nested_iter_id_select(
        nested: &NestedOrderMap,
        select: ResourceIdSelectSlice,
    ) -> impl Iterator<Item=ResourceIdChain> {
        nested.iter_id_select(select).expect("should be in bounds").map(move |(sub_select, _, id_1, layer_2)| {
            layer_2.iter_id_select(sub_select).expect("should be in bounds").map(move |(sub_select, _, id_2, layer_3)| {
                layer_3.iter_id_select(sub_select).expect("should be in bounds").map(move |(_, _, id_3, value)| {
                    ResourceIdChain::from_iter([id_1, id_2, id_3, value.into()])
                })
            }).flatten()
        }).flatten()
    }

    #[rstest]
    #[case::unbounded_exclusive(
        ResourceIdSelection::from(..ResourceIdChain::from_iter(["a", "b", "b"])),
        vec![
            ResourceIdChain::from_iter(["a", "a", "a", "value-a"]),
            ResourceIdChain::from_iter(["a", "a", "b", "value-b"]),
            ResourceIdChain::from_iter(["a", "a", "c", "value-c"]),
            ResourceIdChain::from_iter(["a", "b", "a", "value-a"]),
        ],
    )]
    #[case::unbounded_inclusive(
        ResourceIdSelection::from(..=ResourceIdChain::from_iter(["a", "b", "b"])),
        vec![
            ResourceIdChain::from_iter(["a", "a", "a", "value-a"]),
            ResourceIdChain::from_iter(["a", "a", "b", "value-b"]),
            ResourceIdChain::from_iter(["a", "a", "c", "value-c"]),
            ResourceIdChain::from_iter(["a", "b", "a", "value-a"]),
            ResourceIdChain::from_iter(["a", "b", "b", "value-b"]),
        ],
    )]
    #[case::inclusive_unbounded(
        ResourceIdSelection::from(ResourceIdChain::from_iter(["c", "b", "b"])..),
        vec![
            ResourceIdChain::from_iter(["c", "b", "b", "value-b"]),
            ResourceIdChain::from_iter(["c", "b", "c", "value-c"]),
            ResourceIdChain::from_iter(["c", "c", "a", "value-a"]),
            ResourceIdChain::from_iter(["c", "c", "b", "value-b"]),
            ResourceIdChain::from_iter(["c", "c", "c", "value-c"]),
        ],
    )]
    #[case::inclusive_exclusive(
        ResourceIdSelection::from(
            ResourceIdChain::from_iter(["b", "a", "b"])..ResourceIdChain::from_iter(["b", "c", "b"])
        ),
        vec![
            ResourceIdChain::from_iter(["b", "a", "b", "value-b"]),
            ResourceIdChain::from_iter(["b", "a", "c", "value-c"]),
            ResourceIdChain::from_iter(["b", "b", "a", "value-a"]),
            ResourceIdChain::from_iter(["b", "b", "b", "value-b"]),
            ResourceIdChain::from_iter(["b", "b", "c", "value-c"]),
            ResourceIdChain::from_iter(["b", "c", "a", "value-a"]),
        ],
    )]
    #[case::inclusive_inclusive(
        ResourceIdSelection::from(
            ResourceIdChain::from_iter(["b", "a", "b"])..=ResourceIdChain::from_iter(["b", "c", "b"])
        ),
        vec![
            ResourceIdChain::from_iter(["b", "a", "b", "value-b"]),
            ResourceIdChain::from_iter(["b", "a", "c", "value-c"]),
            ResourceIdChain::from_iter(["b", "b", "a", "value-a"]),
            ResourceIdChain::from_iter(["b", "b", "b", "value-b"]),
            ResourceIdChain::from_iter(["b", "b", "c", "value-c"]),
            ResourceIdChain::from_iter(["b", "c", "a", "value-a"]),
            ResourceIdChain::from_iter(["b", "c", "b", "value-b"]),
        ],
    )]
    #[case::multi_select(
        ResourceIdSelection::from(ResourceIdChain::from_iter(["a", "b"])..ResourceIdChain::from_iter(["a", "c", "c"]))
        & ResourceIdSelection::from(..=ResourceIdChain::from_iter(["a", "b", "b"])),
        vec![
            ResourceIdChain::from_iter(["a", "b", "a", "value-a"]),
            ResourceIdChain::from_iter(["a", "b", "b", "value-b"]),
        ]
    )]
    fn test_iter_id_select(
        nested_order_map: NestedOrderMap,
        #[case] selection: ResourceIdSelection,
        #[case] expected_ids: Vec<ResourceIdChain>,
    ) {
        let ids = nested_iter_id_select(&nested_order_map, selection.to_slice())
            .collect::<Vec<_>>();
        assert_eq!(ids, expected_ids, "iterator produced the wrong set of IDs");
    }
}