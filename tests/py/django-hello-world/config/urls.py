from django.contrib import admin
from django.urls import path

from storage import views

urlpatterns = [
    path("admin/", admin.site.urls),
    path("", views.hello),
    path("notes/", views.notes),
    path("notes/<int:note_id>/", views.get_note),
    path("objects/", views.list_objects),
    path("objects/<path:name>", views.object_content),
]
