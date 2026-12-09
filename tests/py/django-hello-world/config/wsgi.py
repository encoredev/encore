"""WSGI configuration for the Django project."""

import os

from django.core.wsgi import get_wsgi_application
from encore.server import wsgi

os.environ.setdefault("DJANGO_SETTINGS_MODULE", "config.settings")
application = wsgi.Middleware(get_wsgi_application())
