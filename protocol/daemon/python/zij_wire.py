"""Minimal Python client for Zij Agent daemon protocol v1 over a connected socket."""

from __future__ import annotations

import json
import socket
import struct
from typing import Any

PROTOCOL_VERSION = 1
MAX_REQUEST_BYTES = 3 * 1024 * 1024
MAX_RESPONSE_BYTES = 4 * 1024 * 1024


class ProtocolError(RuntimeError):
    """The daemon rejected the request or returned an invalid protocol frame."""


def _read_exact(stream: socket.socket, size: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < size:
        chunk = stream.recv(size - len(chunks))
        if not chunk:
            raise EOFError("daemon closed the connection inside a frame")
        chunks.extend(chunk)
    return bytes(chunks)


def read_frame(stream: socket.socket, maximum: int = MAX_RESPONSE_BYTES) -> dict[str, Any]:
    length = struct.unpack(">I", _read_exact(stream, 4))[0]
    if length == 0 or length > maximum:
        raise ProtocolError(f"invalid daemon frame size {length}")
    value = json.loads(_read_exact(stream, length))
    if not isinstance(value, dict):
        raise ProtocolError("daemon frame must contain a JSON object")
    return value


def write_frame(stream: socket.socket, value: dict[str, Any], maximum: int = MAX_REQUEST_BYTES) -> None:
    body = json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    if not body or len(body) > maximum:
        raise ProtocolError(f"daemon request exceeds the {maximum}-byte frame limit")
    stream.sendall(struct.pack(">I", len(body)) + body)


def request(stream: socket.socket, operation: str, **fields: Any) -> dict[str, Any]:
    envelope = {
        "protocol": PROTOCOL_VERSION,
        "operation": operation,
        "workspace": fields.pop("workspace", None),
        "mode": fields.pop("mode", None),
        "limit": fields.pop("limit", None),
        "session": fields.pop("session", None),
        "after": fields.pop("after", None),
        "data": fields.pop("data", None),
        "client_config": fields.pop("client_config", None),
        "client_configs": fields.pop("client_configs", []),
    }
    if fields:
        raise TypeError(f"unknown request fields: {', '.join(sorted(fields))}")
    write_frame(stream, envelope)
    response = read_frame(stream)
    if response.get("protocol") != PROTOCOL_VERSION:
        raise ProtocolError(f"unsupported daemon envelope version {response.get('protocol')!r}")
    if response.get("status") == "incompatible":
        details = response.get("data", {})
        supported = details.get("supported_protocols", []) if isinstance(details, dict) else []
        raise ProtocolError(
            f"daemon rejected protocol {PROTOCOL_VERSION}; supported versions: {supported}"
        )
    return response
