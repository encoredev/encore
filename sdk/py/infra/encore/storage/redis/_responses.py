"""Decode values in raw RESP replies without converting command metadata."""

from __future__ import annotations

from typing import Any

from ._values import T, decode


def fields(data: Any, as_type: type[T]) -> Any:
    """Decode hash or stream values while preserving field names.

    Decoding errors propagate to the caller.

    Args:
        data: A flat alternating field/value list, nested field/value pairs, a
            field-to-value dictionary, or None.
        as_type: A validated value decoder.

    Returns:
        The corresponding field/value layout with decoded values. None and the
        default bytes mode are preserved.
    """
    if data is None or as_type is bytes:
        return data
    if isinstance(data, dict):
        return {key: decode(value, as_type) for key, value in data.items()}
    if data and isinstance(data[0], (list, tuple)):
        return [[key, decode(value, as_type)] for key, value in data]
    return [
        decode(value, as_type) if index % 2 else value
        for index, value in enumerate(data)
    ]


def entries(data: Any, as_type: type[T]) -> Any:
    """Decode stream entry values while preserving IDs and field names.

    Decoding errors propagate to the caller.

    Args:
        data: A list of [entry ID, fields] pairs, or None. Fields may be None
            for deleted pending entries.
        as_type: A validated value decoder.

    Returns:
        A list of entries with decoded field values. Entry IDs, field names, and
        missing fields are preserved.
    """
    if data is None or as_type is bytes:
        return data
    return [[entry_id, fields(values, as_type)] for entry_id, values in data]


def streams(data: Any, as_type: type[T]) -> Any:
    """Decode stream values while preserving stream keys and reply layout.

    Decoding errors propagate to the caller.

    Args:
        data: An XREAD or XREADGROUP reply: a stream-key dictionary in RESP3, a
            list of [stream key, entries] pairs in RESP2, or None.
        as_type: A validated value decoder.

    Returns:
        The same protocol layout with decoded field values. Stream keys, entry
        IDs, field names, and None are preserved.
    """
    if data is None or as_type is bytes:
        return data
    if isinstance(data, dict):
        return {key: entries(values, as_type) for key, values in data.items()}
    return [[key, entries(values, as_type)] for key, values in data]


def autoclaim(data: Any, as_type: type[T], justid: bool) -> Any:
    """Decode claimed stream entries while preserving claim metadata.

    Decoding errors propagate to the caller.

    Args:
        data: An XAUTOCLAIM reply containing the next scan ID, claimed entries,
            and optionally deleted entry IDs.
        as_type: A validated value decoder.
        justid: Whether the reply contains entry IDs instead of entries.

    Returns:
        The reply with decoded entry values. Scan IDs and deleted IDs are
        unchanged; ID-only replies are returned unchanged.
    """
    if justid or data is None or as_type is bytes:
        return data
    return [data[0], entries(data[1], as_type), *data[2:]]


def stream_info(data: Any, as_type: type[T]) -> Any:
    """Decode values in stream information without changing metadata.

    Decoding errors propagate to the caller.

    Args:
        data: An XINFO STREAM reply: a metadata dictionary in RESP3 or an
            alternating key/value list in RESP2.
        as_type: A validated value decoder.

    Returns:
        The same layout with values decoded in first-entry, last-entry, and
        entries. All other metadata is unchanged.
    """
    if data is None or as_type is bytes:
        return data

    def convert(key: bytes, value: Any) -> Any:
        """Decode only metadata fields containing stored stream entries."""
        if key in (b"first-entry", b"last-entry"):
            return None if value is None else entries([value], as_type)[0]
        if key == b"entries":
            return entries(value, as_type)
        return value

    if isinstance(data, dict):
        return {key: convert(key, value) for key, value in data.items()}
    return [
        convert(data[index - 1], value) if index % 2 else value
        for index, value in enumerate(data)
    ]


def geo_members(data: Any, as_type: type[T]) -> Any:
    """Decode geospatial members without changing result metadata.

    Decoding errors propagate to the caller.

    Args:
        data: A list of members or rows starting with a member. Store variants
            may instead return a count.
        as_type: A validated value decoder.

    Returns:
        Decoded members, with any distances, coordinates, and hashes unchanged.
        Counts and other non-list replies are returned unchanged.
    """
    if not isinstance(data, list) or as_type is bytes:
        return data
    return [
        [decode(row[0], as_type), *row[1:]]
        if isinstance(row, list)
        else decode(row, as_type)
        for row in data
    ]
