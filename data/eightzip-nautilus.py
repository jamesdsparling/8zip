"""Adds "Extract Here with 8zip" to the context menu of archives in Nautilus. Loaded by nautilus-python."""

import gi

gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GObject, Nautilus

DESKTOP_ID = "dev.eightzip.EightZip.desktop"


def supported(file):
    # The desktop file lists the archive types. Recommended leaves out documents that happen to be zip files.
    apps = Gio.AppInfo.get_recommended_for_type(file.get_mime_type())
    return file.get_uri_scheme() == "file" and any(a.get_id() == DESKTOP_ID for a in apps)


class EightZipMenu(GObject.GObject, Nautilus.MenuProvider):
    def get_file_items(self, files):
        if not files or not all(map(supported, files)):
            return []
        item = Nautilus.MenuItem(name="EightZip::extract-here", label="Extract Here with 8zip")
        item.connect("activate", self.extract, [f.get_location() for f in files])
        return [item]

    def extract(self, _item, locations):
        # Launched as an application, so that the new window gets the focus. Runs once for each archive.
        flags = Gio.AppInfoCreateFlags.SUPPORTS_STARTUP_NOTIFICATION
        app = Gio.AppInfo.create_from_commandline("eightzip --extract-here", "8zip", flags)
        app.launch(locations, Gdk.Display.get_default().get_app_launch_context())
