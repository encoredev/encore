//! Conversions between Rust and Postgres values via [`ToSql`] (for query
//! parameters) and [`FromSql`] (for result columns).
//!
//! These traits mirror [`tokio_postgres::types`] so application code only needs
//! to depend on `encore`. Blanket implementations cover every type supported by
//! `tokio_postgres`. To support a custom type, implement [`ToSql`] and
//! [`FromSql`] from this module.
//!
//! [`tokio_postgres::types`]: https://docs.rs/tokio-postgres/latest/tokio_postgres/types/index.html

use std::error::Error as StdError;
use std::fmt;

use tokio_postgres::types as pg;

pub use bytes::BytesMut;
pub use tokio_postgres::types::{Field, Format, IsNull, Kind, Oid, Type, WasNull, WrongType};

pub(super) type BoxError = Box<dyn StdError + Sync + Send>;

/// A Rust type that can be serialized as a Postgres query parameter.
///
/// Automatically implemented for every type supported by `tokio_postgres`,
/// including integers, floats, `bool`, `&str`, `String`, `&[u8]`, `Vec<u8>`,
/// `Option<T>` (`NULL` for `None`), and slices or `Vec`s of those types.
pub trait ToSql: fmt::Debug {
    /// Converts the value into the Postgres type `ty`, appending it to `out`.
    ///
    /// The caller has checked that [`ToSql::accepts`] `ty`.
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError>
    where
        Self: Sized;

    /// Whether the type can be converted to the Postgres type `ty`.
    fn accepts(ty: &Type) -> bool
    where
        Self: Sized;

    /// [`ToSql::to_sql`], checking [`ToSql::accepts`] first. Implement it with
    /// [`to_sql_checked!`].
    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError>;

    /// The format the value is encoded in.
    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Binary
    }
}

impl<T: pg::ToSql + ?Sized> ToSql for T {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError>
    where
        Self: Sized,
    {
        pg::ToSql::to_sql(self, ty, out)
    }

    fn accepts(ty: &Type) -> bool
    where
        Self: Sized,
    {
        <T as pg::ToSql>::accepts(ty)
    }

    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        pg::ToSql::to_sql_checked(self, ty, out)
    }

    fn encode_format(&self, ty: &Type) -> Format {
        pg::ToSql::encode_format(self, ty)
    }
}

/// Implements [`ToSql::to_sql_checked`] in an implementation of [`ToSql`].
///
/// ```
/// use encore::storage::postgres::types::{to_sql_checked, BytesMut, IsNull, ToSql, Type};
///
/// #[derive(Debug)]
/// struct Celsius(f64);
///
/// impl ToSql for Celsius {
///     fn to_sql(
///         &self,
///         ty: &Type,
///         out: &mut BytesMut,
///     ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
///         self.0.to_sql(ty, out)
///     }
///
///     fn accepts(ty: &Type) -> bool {
///         <f64 as ToSql>::accepts(ty)
///     }
///
///     to_sql_checked!();
/// }
/// ```
#[doc(hidden)]
#[macro_export]
macro_rules! __postgres_to_sql_checked {
    () => {
        fn to_sql_checked(
            &self,
            ty: &$crate::storage::postgres::types::Type,
            out: &mut $crate::storage::postgres::types::BytesMut,
        ) -> ::std::result::Result<
            $crate::storage::postgres::types::IsNull,
            ::std::boxed::Box<dyn ::std::error::Error + ::std::marker::Sync + ::std::marker::Send>,
        > {
            $crate::storage::postgres::types::__to_sql_checked(self, ty, out)
        }
    };
}

#[doc(inline)]
pub use crate::__postgres_to_sql_checked as to_sql_checked;

#[doc(hidden)]
pub fn __to_sql_checked<T: ToSql>(
    value: &T,
    ty: &Type,
    out: &mut BytesMut,
) -> Result<IsNull, BoxError> {
    if !T::accepts(ty) {
        return Err(Box::new(WrongType::new::<T>(ty.clone())));
    }
    value.to_sql(ty, out)
}

mod sealed {
    pub trait Sealed {}
}

/// A sealed trait for parameters accepted by `_raw` query methods: a [`ToSql`]
/// value, reference, or boxed trait object.
pub trait BorrowToSql: sealed::Sealed {
    /// The parameter as a `ToSql` trait object.
    fn borrow_to_sql(&self) -> &dyn ToSql;
}

impl sealed::Sealed for &dyn ToSql {}

impl BorrowToSql for &dyn ToSql {
    fn borrow_to_sql(&self) -> &dyn ToSql {
        *self
    }
}

impl sealed::Sealed for Box<dyn ToSql + Sync + '_> {}

impl BorrowToSql for Box<dyn ToSql + Sync + '_> {
    fn borrow_to_sql(&self) -> &dyn ToSql {
        self.as_ref()
    }
}

impl sealed::Sealed for Box<dyn ToSql + Sync + Send + '_> {}

impl BorrowToSql for Box<dyn ToSql + Sync + Send + '_> {
    fn borrow_to_sql(&self) -> &dyn ToSql {
        self.as_ref()
    }
}

impl sealed::Sealed for &(dyn ToSql + Sync) {}

impl BorrowToSql for &(dyn ToSql + Sync) {
    fn borrow_to_sql(&self) -> &dyn ToSql {
        *self
    }
}

impl<T: ToSql> sealed::Sealed for T {}

impl<T: ToSql> BorrowToSql for T {
    fn borrow_to_sql(&self) -> &dyn ToSql {
        self
    }
}

/// A parameter as `tokio_postgres` takes it.
pub(super) struct Param<P>(pub(super) P);

impl<P: BorrowToSql> fmt::Debug for Param<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.borrow_to_sql().fmt(f)
    }
}

impl<P: BorrowToSql> pg::ToSql for Param<P> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        self.0.borrow_to_sql().to_sql_checked(ty, out)
    }

    // The parameter checks the type itself, in `to_sql_checked`.
    fn accepts(_: &Type) -> bool {
        true
    }

    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        self.0.borrow_to_sql().to_sql_checked(ty, out)
    }

    fn encode_format(&self, ty: &Type) -> Format {
        self.0.borrow_to_sql().encode_format(ty)
    }
}

/// A Rust type that can be deserialized from a Postgres [`Row`](super::Row)
/// column.
///
/// Automatically implemented for every type supported by `tokio_postgres`, with
/// `Option<T>` decoding `NULL` as `None`.
pub trait FromSql<'a>: Sized {
    /// Creates a value from the Postgres value `raw`, of type `ty`.
    ///
    /// The caller has checked that [`FromSql::accepts`] `ty`.
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError>;

    /// Creates a value from `NULL`. Returns [`WasNull`] by default.
    #[allow(unused_variables)]
    fn from_sql_null(ty: &Type) -> Result<Self, BoxError> {
        Err(Box::new(WasNull))
    }

    /// Dispatches to [`FromSql::from_sql`] or [`FromSql::from_sql_null`]
    /// depending on whether `raw` is `Some` or `None`.
    fn from_sql_nullable(ty: &Type, raw: Option<&'a [u8]>) -> Result<Self, BoxError> {
        match raw {
            Some(raw) => Self::from_sql(ty, raw),
            None => Self::from_sql_null(ty),
        }
    }

    /// Whether the type can be created from the Postgres type `ty`.
    fn accepts(ty: &Type) -> bool;
}

impl<'a, T: pg::FromSql<'a>> FromSql<'a> for T {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        <T as pg::FromSql>::from_sql(ty, raw)
    }

    fn from_sql_null(ty: &Type) -> Result<Self, BoxError> {
        <T as pg::FromSql>::from_sql_null(ty)
    }

    fn from_sql_nullable(ty: &Type, raw: Option<&'a [u8]>) -> Result<Self, BoxError> {
        <T as pg::FromSql>::from_sql_nullable(ty, raw)
    }

    fn accepts(ty: &Type) -> bool {
        <T as pg::FromSql>::accepts(ty)
    }
}

/// A [`FromSql`] type that borrows nothing from the row it is read from.
pub trait FromSqlOwned: for<'a> FromSql<'a> {}

impl<T> FromSqlOwned for T where T: for<'a> FromSql<'a> {}

/// A column value as `tokio_postgres` reads it.
pub(super) struct Decoded<T>(pub(super) T);

impl<'a, T: FromSql<'a>> pg::FromSql<'a> for Decoded<T> {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        T::from_sql(ty, raw).map(Decoded)
    }

    fn from_sql_null(ty: &Type) -> Result<Self, BoxError> {
        T::from_sql_null(ty).map(Decoded)
    }

    fn from_sql_nullable(ty: &Type, raw: Option<&'a [u8]>) -> Result<Self, BoxError> {
        T::from_sql_nullable(ty, raw).map(Decoded)
    }

    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }
}
