"""Adapt Encore's listen address to Django's development server."""

import logging
import os

from django.core.management import execute_from_command_line
from encore.logs import StructuredLogHandler


def main() -> None:
    os.environ.setdefault("DJANGO_SETTINGS_MODULE", "config.settings")
    # `logging` records write structured JSON with the current span's ids.
    logging.basicConfig(level=logging.INFO, handlers=[StructuredLogHandler()])
    address = os.environ.get("ENCORE_LISTEN_ADDR", "127.0.0.1:8000")
    # Encore restarts the service on changes; a second reloader is unnecessary.
    execute_from_command_line(["manage.py", "runserver", address, "--noreload"])


if __name__ == "__main__":
    main()
