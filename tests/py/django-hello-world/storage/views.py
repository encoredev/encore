"""Synchronous Django views bridging to Encore's async storage API."""

import logging
from dataclasses import asdict

from asgiref.sync import async_to_sync
from django.http import HttpRequest, HttpResponse, JsonResponse
from django.views.decorators.csrf import csrf_exempt
from django.views.decorators.http import require_GET, require_http_methods
from encore import logs, tracing
from encore.storage import objects

from .forms import NoteForm
from .models import Note
from .resources import uploads

logger = logging.getLogger(__name__)


@require_GET
def hello(request: HttpRequest) -> JsonResponse:
    return JsonResponse({"message": "Hello from Django!", "bucket": uploads.name})


async def _list_entries(prefix: str | None) -> list[dict]:
    return [asdict(entry) async for entry in uploads.list(prefix=prefix, limit=100)]


# Django views are synchronous, so the bucket's coroutines run through
# async_to_sync. Each is called here, where Encore sees which operation the
# service performs, rather than passed to it as `uploads.upload`.
async def _upload(name: str, data: bytes, content_type: str, if_not_exists: bool):
    return await uploads.upload(
        name, data, content_type=content_type, if_not_exists=if_not_exists
    )


async def _remove(name: str) -> None:
    await uploads.remove(name)


async def _download(name: str) -> bytes:
    return await (await uploads.download(name)).read()


@require_GET
def list_objects(request: HttpRequest) -> JsonResponse:
    return JsonResponse(
        {"objects": async_to_sync(_list_entries)(request.GET.get("prefix"))}
    )


@csrf_exempt  # This stateless API demo has no cookie-based authentication.
@require_http_methods(["PUT", "GET", "DELETE"])
def object_content(request: HttpRequest, name: str) -> HttpResponse:
    try:
        if request.method == "PUT":
            attrs = async_to_sync(_upload)(
                name,
                request.body,
                request.content_type or "application/octet-stream",
                request.GET.get("if_not_exists") == "true",
            )
            return JsonResponse(asdict(attrs))
        if request.method == "DELETE":
            async_to_sync(_remove)(name)
            return HttpResponse(status=204)
        with tracing.span("read object"):
            logs.info("reading object", object=name)
            data = async_to_sync(_download)(name)
        return HttpResponse(data, content_type="application/octet-stream")
    except objects.ObjectNotFound:
        return JsonResponse({"detail": "Object not found"}, status=404)
    except objects.PreconditionFailed as error:
        logger.warning("Object operation precondition failed", exc_info=error)
        return JsonResponse({"detail": "Precondition failed"}, status=412)


@csrf_exempt  # Stateless API example, like the object upload endpoint.
@require_http_methods(["GET", "POST"])
def notes(request: HttpRequest) -> JsonResponse:
    if request.method == "POST":
        form = NoteForm(request.POST)
        if not form.is_valid():
            return JsonResponse({"errors": form.errors.get_json_data()}, status=400)
        note = form.save()
        return JsonResponse({"id": note.pk, "title": note.title}, status=201)
    return JsonResponse({"notes": list(Note.objects.values("id", "title")[:100])})


@require_GET
def get_note(request: HttpRequest, note_id: int) -> JsonResponse:
    try:
        note = Note.objects.get(pk=note_id)
    except Note.DoesNotExist:
        return JsonResponse({"detail": "Note not found"}, status=404)
    return JsonResponse({"id": note.pk, "title": note.title})
