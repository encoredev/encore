"""Run with encore test; these requests use real Encore object storage."""

from contextlib import suppress
from uuid import uuid4

import pytest
from asgiref.sync import async_to_sync
from django.test import Client
from encore.storage import objects

from config.wsgi import application  # Configure Django before constructing clients.
from storage.resources import uploads


async def _remove(name: str) -> None:
    await uploads.remove(name)


@pytest.fixture
def object_name():
    name = f"django-test/{uuid4().hex}.bin"
    yield name
    with suppress(objects.ObjectNotFound):
        async_to_sync(_remove)(name)


def test_storage_endpoints(object_name):
    client = Client()
    response = client.get("/")
    assert response.status_code == 200
    assert response.json() == {"message": "Hello from Django!", "bucket": "uploads"}
    path = f"/objects/{object_name}"
    assert (client.get(path)).status_code == 404
    payload = b"hello\x00\xff"
    response = client.put(path, data=payload, content_type="application/octet-stream")
    assert response.status_code == 200
    attrs = response.json()
    assert attrs["name"] == object_name
    assert attrs["size"] == len(payload)
    assert attrs["content_type"] == "application/octet-stream"
    assert attrs["etag"]
    assert (client.get(path)).content == payload
    response = client.put(
        path + "?if_not_exists=true",
        data=b"replacement",
        content_type="application/octet-stream",
    )
    assert response.status_code == 412
    assert (client.get(path)).content == payload
    response = client.get("/objects/", {"prefix": object_name})
    assert response.status_code == 200
    assert response.json()["objects"] == [
        {
            "name": object_name,
            "size": len(payload),
            "etag": attrs["etag"],
            "is_prefix": False,
            # A listing says when the object was written, as attrs does.
            "last_modified": attrs["last_modified"],
        }
    ]
    assert (client.post(path)).status_code == 405
    assert (client.delete(path)).status_code == 204
    assert (client.get(path)).status_code == 404
