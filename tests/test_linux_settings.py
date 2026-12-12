import datetime
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import linux_settings
from linux_settings import SettingsStore


@unittest.skipUnless(sys.platform.startswith("linux"), "仅在 Linux 上运行")
class SettingsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="easicam-settings-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.config = self.root / "config"
        self.photos = self.root / "photos"
        self.store = SettingsStore(self.photos, self.config)

    def create_photo(self, name):
        folder = self.store.photo_directory()
        folder.mkdir(parents=True, exist_ok=True)
        photo = folder / name
        photo.write_bytes(b"photo")
        return photo

    def test_video_profiles_follow_device_and_keep_legacy_values(self):
        self.store.save_settings({"camera_device": "A", "resolution": [1920, 1080],
                                  "prefer_high_frame_rate": False})
        settings = self.store.settings
        prefs = settings["video_profiles"]
        prefs["B"] = {"resolution": [1280, 720], "prefer_high_frame_rate": True}
        self.assertNotIn("B", self.store.settings["video_profiles"])
        self.store.save_settings({"camera_device": "B", "video_profiles": prefs})
        stored = SettingsStore(self.photos, self.config).settings
        self.assertEqual(linux_settings.video_settings(stored, "A")["resolution"], [1920, 1080])
        self.assertTrue(linux_settings.video_settings(stored, "B")["prefer_high_frame_rate"])
        self.assertIsNone(linux_settings.video_settings(stored, "C")["resolution"])

    def test_settings_round_trip_and_validation(self):
        self.assertEqual(self.store.settings["retention_days"], 180)
        self.store.save_settings({"retention_days": None, "resolution": (1920, 1080),
                                  "camera_device": "stable-camera-id", "appearance": "dark",
                                  "prefer_high_frame_rate": False})
        stored = SettingsStore(self.photos, self.config).settings
        self.assertEqual(stored, self.store.settings)
        self.assertIsNone(stored["retention_days"])
        self.assertEqual(stored["resolution"], [1920, 1080])
        for invalid in ({"photo_dir": "relative"}, {"retention_days": 0}):
            with self.assertRaises(ValueError):
                self.store.save_settings(invalid)
        self.assertEqual(stored, self.store.settings)

    def test_login_startup_manages_only_its_own_desktop_entry(self):
        desktop = self.root / "autostart" / "easicam-resident.desktop"
        self.assertFalse(self.store.autostart_enabled())
        self.store.save_settings({"autostart": True})
        self.assertTrue(SettingsStore(self.photos, self.config).autostart_enabled())
        self.assertIn("\nExec=easicam resident\n", desktop.read_text(encoding="utf-8"))
        self.store.save_settings({"autostart": False})
        self.assertFalse(desktop.exists())

        foreign = "[Desktop Entry]\nExec=external-start\n"
        desktop.write_text(foreign, encoding="utf-8")
        with self.assertRaises(FileExistsError):
            self.store.save_settings({"autostart": True})
        self.store.set_autostart(False)
        self.assertEqual(desktop.read_text(encoding="utf-8"), foreign)

        desktop.unlink()
        target = self.root / "external.desktop"
        target.write_text(foreign, encoding="utf-8")
        desktop.symlink_to(target)
        with self.assertRaises(FileExistsError):
            self.store.set_autostart(True)
        self.store.set_autostart(False)
        self.assertTrue(desktop.is_symlink())
        self.assertEqual(target.read_text(encoding="utf-8"), foreign)

    def test_retention_only_deletes_registered_unchanged_files(self):
        self.store.save_settings({"retention_days": 1})
        expired = self.create_photo("expired.jpg")
        protected = self.create_photo("protected.jpg")
        replaced = self.create_photo("replaced.jpg")
        edited = self.create_photo("edited.jpg")
        unrelated = self.create_photo("unregistered.jpg")
        linked = self.create_photo("linked.jpg")
        for photo in (expired, protected, replaced, edited, linked):
            self.store.register_photo(photo)
        replaced.unlink()
        replaced.write_bytes(b"new")
        edited.write_bytes(b"changes")
        linked.unlink()
        linked.symlink_to(unrelated)
        tomorrow = datetime.date.today() + datetime.timedelta(days=1)
        self.assertEqual(self.store.cleanup_photos([protected], today=tomorrow), 1)
        self.assertFalse(expired.exists())
        for untouched in (protected, replaced, edited, unrelated, linked):
            self.assertTrue(untouched.exists())
        self.assertEqual(self.store.managed_photos(), (protected,))

    def test_replaced_directory_and_links_are_kept(self):
        self.store.save_settings({"retention_days": 1})
        photo = self.create_photo("capture.jpg")
        self.store.register_photo(photo)
        old = photo.parent.rename(self.photos / "original")
        photo.parent.mkdir()
        os.link(str(old / photo.name), str(photo))
        alias = photo.with_name("alias.jpg")
        alias.symlink_to(photo)
        for unowned in (photo, alias):
            with self.assertRaises(ValueError):
                self.store.register_photo(unowned)
        tomorrow = datetime.date.today() + datetime.timedelta(days=1)
        self.assertEqual(self.store.cleanup_photos(today=tomorrow), 0)
        self.assertTrue(photo.exists())
        self.assertTrue((old / photo.name).exists())
        self.assertFalse(self.store.delete_photo(photo))

    def test_prior_photo_locations_and_disabled_retention(self):
        photo = self.create_photo("capture.jpg")
        self.store.register_photo(photo)
        new_dir = self.root / "new-photos"
        self.store.save_settings({"photo_dir": str(new_dir), "retention_days": None})
        reopened = SettingsStore(self.photos, self.config)
        self.assertEqual(reopened.managed_photo_roots(), (new_dir, self.photos))
        self.assertEqual(reopened.managed_photos(), (photo,))
        later = datetime.date.today() + datetime.timedelta(days=365)
        self.assertEqual(reopened.cleanup_photos(today=later), 0)
        self.assertTrue(photo.exists())
        self.assertTrue(reopened.delete_photo(photo))
        self.assertFalse(photo.exists())

    def test_recovery_requires_unclean_current_day(self):
        payload = {"photos": ["/photo.jpg"], "ink": [[1, 2], [3, 4]]}
        self.store.save_recovery(payload)
        reopened = SettingsStore(self.photos, self.config)
        activity, recovered = reopened.load_recovery()
        self.assertEqual(activity.date(), datetime.date.today())
        self.assertEqual(recovered, payload)
        opened_path = self.config / "recovery.json"
        yesterday = datetime.date.today() - datetime.timedelta(days=1)
        record = json.loads(opened_path.read_text(encoding="utf-8"))
        record["day"] = yesterday.isoformat()
        opened_path.write_text(json.dumps(record), encoding="utf-8")
        self.assertIsNone(reopened.load_recovery())
        self.assertFalse(opened_path.exists())
        self.store.save_recovery(payload)
        self.store.clear_recovery()
        self.assertIsNone(reopened.load_recovery())

    def test_atomic_recovery_keeps_last_complete_snapshot(self):
        self.store.save_recovery({"photo": "old"})
        with patch.object(linux_settings, "_RECOVERY_LIMIT", 128):
            with self.assertRaises(ValueError):
                self.store.save_recovery({"photo": "x" * 200})
        self.assertEqual(self.store.load_recovery()[1], {"photo": "old"})


if __name__ == "__main__":
    unittest.main()
