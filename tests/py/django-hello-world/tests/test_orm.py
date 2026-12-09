"""Django migrations and ORM queries against Encore's isolated test database."""

from uuid import uuid4

import pytest
import asyncio

from asgiref.sync import async_to_sync
from django.core.management import call_command
from django.db import connections
from django.test import Client
from encore import testing

from config.wsgi import application  # Configure Django and populate its app registry.
from storage.models import Note
from storage.resources import db


def migrate() -> None:
    # Encore supplies the isolated database; Django owns its schema.
    call_command("migrate", interactive=False, verbosity=0)
    # A database is copied for each test only once no one is connected to it.
    connections.close_all()


# Migrated once per run; each test starts from a copy. The setup runs on an
# event loop, where Django runs nothing synchronous.
MIGRATED = testing.Fixture("migrated", setup=lambda: asyncio.to_thread(migrate))
pytestmark = pytest.mark.encore(fixture=MIGRATED)


@pytest.fixture
def note_title():
    title = f"note-{uuid4().hex}"
    yield title
    Note.objects.filter(title=title).delete()


def test_orm_uses_encore_database(note_title):
    client = Client()
    response = client.post("/notes/", {"title": note_title})
    assert response.status_code == 201
    created = response.json()
    assert created["title"] == note_title
    assert Note.objects.get(pk=created["id"]).title == note_title

    # Independent SDK query confirms the ORM wrote to the Encore database.
    row = async_to_sync(
        db.query("SELECT title FROM storage_note WHERE id = $1", created["id"]).one
    )()
    assert row == {"title": note_title}
    response = client.get(f"/notes/{created['id']}/")
    assert response.status_code == 200
    assert response.json() == created

    response = client.get("/notes/")
    assert response.status_code == 200
    assert created in response.json()["notes"]

    response = client.post(f"/notes/{created['id']}/", {"title": "Changed"})
    assert response.status_code == 405
    assert Note.objects.get(pk=created["id"]).title == note_title

    Note.objects.filter(pk=created["id"]).delete()
    response = client.get(f"/notes/{created['id']}/")
    assert response.status_code == 404
    assert response.json() == {"detail": "Note not found"}


def test_note_validation():
    response = Client().post("/notes/", {"title": ""})
    assert response.status_code == 400
    assert response.json()["errors"]["title"][0]["code"] == "required"
