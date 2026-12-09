"""Encoding and explicit per-command decoding of Redis values."""

from __future__ import annotations

from typing import Protocol, TypeVar, Union, cast

_R = TypeVar("_R", bound="RedisValue")


class RedisValue(Protocol):
    """A value that can serialize itself to Redis and reconstruct itself.

    Implementing these methods is sufficient; inheritance is not required.
    Encoding must return bytes. Decoding errors propagate to the caller.
    """

    def encode(self) -> bytes:
        """Serialize this value for storage in Redis.

        The SDK calls this method when writing a custom value. Encoding errors
        propagate to the caller before the command is sent.

        Returns:
            The bytes to store. The class's decode() method must be able to
            reconstruct the value from these bytes.
        """
        ...

    @classmethod
    def decode(cls: type[_R], data: bytes) -> _R:
        """Reconstruct a value from its stored representation.

        The SDK calls this method for reads such as db.string.get[MyValue](key).
        Raise an exception if the bytes cannot be decoded; decoding errors
        propagate to the caller rather than being treated as missing values.

        Args:
            data: The stored representation produced by encode().

        Returns:
            An instance of the class on which decode() was called.
        """
        ...


# Union (rather than |) keeps this runtime type alias compatible with Python 3.9.
Value = Union[int, float, str, bytes, RedisValue]
T = TypeVar("T", bound=Value)
U = TypeVar("U", bound=Value)


def encode(value: Value) -> bytes:
    """Encode a value for a Redis command.

    Floats use Python's repr() as ASCII text, including nan and infinities.
    Redis numeric commands may reject non-finite values. Custom encoding errors
    propagate before the command is sent.

    Args:
        value: Bytes, UTF-8 text, an integer, a float, or a RedisValue
            implementation. Booleans are not supported. Custom encoders must
            return bytes.

    Returns:
        Bytes unchanged, UTF-8-encoded text, ASCII numeric text, or the
        custom encoder's result.
    """
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode("utf-8")
    if isinstance(value, bool):
        raise TypeError(
            "Redis values must be bytes, str, int, float, or RedisValue; not bool"
        )
    if isinstance(value, int):
        return str(value).encode("ascii")
    if isinstance(value, float):
        return repr(value).encode("ascii")
    encoder = getattr(value, "encode", None)
    if not callable(encoder):
        raise TypeError("Redis values must be bytes, str, int, float, or RedisValue")
    result = encoder()
    if not isinstance(result, bytes):
        raise TypeError("RedisValue.encode() must return bytes")
    return result


def decode(data: bytes, as_type: type[T]) -> T:
    """Decode one stored value using a validated decoder.

    Custom decoding errors propagate to the caller. This helper does not decode
    keys, field names, or other command metadata.

    Args:
        data: The stored value.
        as_type: bytes, str, int, float, or a class implementing RedisValue.

    Returns:
        The value decoded as as_type; bytes are returned unchanged.

    Raises:
        UnicodeDecodeError: The stored value is not UTF-8 when as_type is str.
        ValueError: The stored value cannot be parsed when as_type is int or
            float.
    """
    if as_type is bytes:
        return cast(T, data)
    if as_type is str:
        return cast(T, data.decode("utf-8"))
    if as_type is int:
        return cast(T, int(data))
    if as_type is float:
        return cast(T, float(data))
    return cast(T, cast("type[RedisValue]", as_type).decode(data))


def validate_decoder(as_type: type[T]) -> None:
    """Validate a decoder before a command can affect Redis.

    Args:
        as_type: The proposed runtime decoder class.

    Raises:
        TypeError: The decoder is not bytes, str, int, float, or a class with a
            callable decode() method.
    """
    if as_type in (bytes, str, int, float):
        return
    if not isinstance(as_type, type) or not callable(getattr(as_type, "decode", None)):
        raise TypeError(
            "The type argument must be bytes, str, int, float, or a RedisValue class"
        )


def decode_optional(data: bytes | None, as_type: type[T]) -> T | None:
    """Decode a stored value, preserving None for a missing value.

    Args:
        data: A stored value or None.
        as_type: A validated value decoder.

    Returns:
        The decoded value, or None without invoking the decoder.
    """
    return None if data is None else decode(data, as_type)


def decode_pop(
    data: bytes | list[bytes] | None, as_type: type[T]
) -> T | list[T] | None:
    """Decode a single value or collection returned by a pop command.

    Args:
        data: A single value, a list of values, or None for a missing key.
        as_type: A validated value decoder.

    Returns:
        A decoded value, a list of decoded values, or None, matching the input
        shape. Empty lists stay empty. Decoding errors propagate.
    """
    if isinstance(data, list):
        return [decode(value, as_type) for value in data]
    return decode_optional(data, as_type)


def decode_sorted(
    data: bytes | list[bytes] | list[tuple[bytes, float]] | None,
    as_type: type[T],
) -> T | list[T] | list[tuple[T, float]] | None:
    """Decode sorted-set members while preserving scores and reply shape.

    Args:
        data: A member, a list of members, a list of (member, score) tuples, or
            None for a missing key.
        as_type: A validated member decoder.

    Returns:
        The same reply shape with decoded members and unchanged numeric scores.
        Empty lists and None are preserved. Decoding errors propagate.
    """
    if isinstance(data, list):
        if data and isinstance(data[0], tuple):
            return [
                (decode(member, as_type), score)
                for member, score in cast("list[tuple[bytes, float]]", data)
            ]
        return [decode(member, as_type) for member in cast("list[bytes]", data)]
    return decode_optional(data, as_type)
