"""Encore discovers this declaration and provisions storage and PostgreSQL."""

from encore.storage import objects
from encore.storage import postgres

uploads = objects.Bucket("uploads")

# Django manages the schema through its own migrations.
db = postgres.Database("django")
