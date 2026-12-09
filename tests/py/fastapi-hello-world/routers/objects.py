"""Object-storage API examples."""

from typing import Annotated

from encore.storage import objects
from fastapi import APIRouter, Body, Query, Response

from dependencies import StorageBucket
from resources import public_uploads, uploads

router = APIRouter(tags=["objects"])


# Keep the original quick upload demo alongside the parameterized API examples.
@router.post("/upload")
async def test_upload() -> objects.ObjectAttrs:
    return await uploads.upload("hello.txt", b"Hello!", content_type="text/plain")


@router.put("/objects")
async def upload_object(
    name: str,
    data: Annotated[bytes, Body(media_type="application/octet-stream")],
    bucket: StorageBucket,
    content_type: str = "application/octet-stream",
    not_exists: bool = False,
) -> objects.ObjectAttrs:
    """Upload raw bytes; not_exists rejects replacing an existing object."""
    return await bucket.upload(
        name,
        data,
        content_type=content_type,
        if_not_exists=not_exists,
    )


@router.get("/objects")
async def list_objects(
    bucket: StorageBucket,
    prefix: str | None = None,
    limit: Annotated[int, Query(ge=0)] = 100,
) -> list[objects.ListEntry]:
    """List up to limit objects, optionally under a key prefix."""
    return [entry async for entry in bucket.list(prefix=prefix, limit=limit)]


@router.get("/objects/attrs")
async def object_attrs(
    name: str,
    bucket: StorageBucket,
    version: str | None = None,
) -> objects.ObjectAttrs:
    return await bucket.attrs(name, version=version)


@router.get("/objects/exists")
async def object_exists(
    name: str,
    bucket: StorageBucket,
    version: str | None = None,
) -> dict[str, bool]:
    return {"exists": await bucket.exists(name, version=version)}


@router.get("/objects/content", response_class=Response)
async def download_object(
    name: str,
    bucket: StorageBucket,
    version: str | None = None,
    offset: Annotated[int, Query(ge=0)] = 0,
    length: Annotated[int | None, Query(gt=0)] = None,
) -> Response:
    """Download bytes, optionally selecting a version or an offset and length."""
    download = await bucket.download(
        name,
        version=version,
        offset=offset,
        length=length,
    )
    return Response(
        content=await download.read(), media_type="application/octet-stream"
    )


@router.delete("/objects", status_code=204)
async def remove_object(
    name: str,
    bucket: StorageBucket,
    version: str | None = None,
) -> Response:
    """Delete an object, or a specific version in a versioned bucket."""
    await bucket.remove(name, version=version)
    return Response(status_code=204)


@router.get("/objects/signed-upload-url")
async def signed_upload_url(
    name: str,
    bucket: StorageBucket,
    ttl: Annotated[int, Query(ge=1, le=604800)] = 3600,
) -> dict[str, str]:
    """Generate a PUT URL. The local emulator does not support signed PUT requests."""
    return {"url": await bucket.signed_upload_url(name, ttl=ttl)}


@router.get("/objects/signed-download-url")
async def signed_download_url(
    name: str,
    bucket: StorageBucket,
    ttl: Annotated[int, Query(ge=1, le=604800)] = 3600,
) -> dict[str, str]:
    return {"url": await bucket.signed_download_url(name, ttl=ttl)}


@router.get("/objects/public-url")
def public_url(name: str) -> dict[str, str]:
    """Get a permanent URL for an object uploaded to public-uploads."""
    return {"url": public_uploads.public_url(name)}
