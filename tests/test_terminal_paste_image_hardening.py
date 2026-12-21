from __future__ import annotations

import shlex
import stat
import tempfile
import urllib.parse
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase

from termdeck import gtk_app
from termdeck.gtk_app import AttachTerminal, _local_image_path_from_uri_text


class TerminalStub:
    def __init__(self) -> None:
        self.calls: list[object] = []

    def get_has_selection(self) -> bool:
        return False

    def unselect_all(self) -> None:
        self.calls.append("unselect_all")

    def paste_text(self, text: str) -> None:
        self.calls.append(("paste_text", text))

    def paste_clipboard(self) -> None:
        self.calls.append("paste_clipboard")

    def paste_primary(self) -> None:
        self.calls.append("paste_primary")


class AtomStub:
    def __init__(self, name: str) -> None:
        self._name = name

    def name(self) -> str:
        return self._name


class SelectionDataStub:
    def __init__(self, payload: bytes | None) -> None:
        self._payload = payload

    def get_data(self) -> bytes | None:
        return self._payload

    def get_length(self) -> int:
        return len(self._payload) if self._payload is not None else -1


class TargetClipboardStub:
    def __init__(
        self,
        *,
        targets: list[str],
        text: str = "",
        image=None,
        raw_by_mime: dict[str, bytes] | None = None,
    ) -> None:
        self.targets = targets
        self.text = text
        self.image = image
        self.raw_by_mime = raw_by_mime or {}
        self.image_requests = 0
        self.text_requests = 0

    def request_targets(self, callback, *_args) -> None:
        callback(self, [AtomStub(t) for t in self.targets], None)

    def request_text(self, callback, *_args) -> None:
        self.text_requests += 1
        callback(self, self.text, None)

    def request_image(self, callback, *_args) -> None:
        self.image_requests += 1
        callback(self, self.image, None)

    def request_contents(self, atom, callback, *_args) -> None:
        mime = atom.name() if hasattr(atom, "name") else str(atom)
        callback(self, SelectionDataStub(self.raw_by_mime.get(mime)), None)


class ImageStub:
    def __init__(self, payload: bytes = b"\x89PNG\r\n\x1a\npixbuf") -> None:
        self.payload = payload

    def savev(self, path: str, file_type: str, _keys, _values) -> bool:
        assert file_type == "png"
        Path(path).write_bytes(self.payload)
        return True


def make_attach(clipboard, *, last_text: str = ""):
    terminal = TerminalStub()
    attach = SimpleNamespace(
        terminal=terminal,
        _last_copied_text=last_text,
        _clipboard_image_paths=set(),
    )
    attach._system_clipboard = (
        lambda selection: clipboard if selection == gtk_app.Gdk.SELECTION_CLIPBOARD else None
    )
    attach._feed_text = lambda text: AttachTerminal._feed_text(attach, text)
    attach._paste_clipboard_image = lambda image: AttachTerminal._paste_clipboard_image(attach, image)
    attach._paste_clipboard_image_bytes = (
        lambda payload, **kw: AttachTerminal._paste_clipboard_image_bytes(attach, payload, **kw)
    )
    return attach, terminal


class TerminalPasteImageHardeningTest(TestCase):
    def test_file_uri_image_decodes_to_shell_quoted_local_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            image_path = Path(tmp) / "screen shot 1.png"
            image_path.write_bytes(b"\x89PNG\r\n\x1a\n1234")
            uri = f"file://{urllib.parse.quote(str(image_path))}"

            self.assertEqual(_local_image_path_from_uri_text(uri), shlex.quote(str(image_path)))

            text_file = Path(tmp) / "notes.txt"
            text_file.write_text("hello", encoding="utf-8")
            self.assertIsNone(_local_image_path_from_uri_text(f"file://{urllib.parse.quote(str(text_file))}"))
            self.assertIsNone(_local_image_path_from_uri_text("file:///nonexistent/missing.png"))
            self.assertIsNone(_local_image_path_from_uri_text("https://example.com/a.png"))

            clip = TargetClipboardStub(targets=["UTF8_STRING", "text/uri-list"], text=uri)
            attach, terminal = make_attach(clip)
            AttachTerminal._paste_from_selection(attach, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)
            self.assertEqual(terminal.calls, [("paste_text", shlex.quote(str(image_path)))])

    def test_image_only_targets_paste_pixbuf_without_requesting_text(self) -> None:
        clip = TargetClipboardStub(targets=["image/png", "text/html"], image=ImageStub())
        attach, terminal = make_attach(clip, last_text="old-copy")
        AttachTerminal._paste_from_selection(attach, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)

        self.assertEqual(clip.text_requests, 0)
        self.assertEqual(clip.image_requests, 1)
        self.assertEqual(len(attach._clipboard_image_paths), 1)
        saved = Path(next(iter(attach._clipboard_image_paths)))
        try:
            self.assertEqual(terminal.calls, [("paste_text", shlex.quote(str(saved)))])
        finally:
            AttachTerminal._cleanup_clipboard_images(attach)

    def test_image_only_targets_fall_back_to_raw_request_contents_bytes(self) -> None:
        raw_png = b"\x89PNG\r\n\x1a\nraw-bytes"
        clip = TargetClipboardStub(
            targets=["image/png"],
            image=None,
            raw_by_mime={"image/png": raw_png},
        )
        attach, terminal = make_attach(clip, last_text="stale-text")
        AttachTerminal._paste_from_selection(attach, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)

        self.assertEqual(len(attach._clipboard_image_paths), 1)
        saved = Path(next(iter(attach._clipboard_image_paths)))
        try:
            self.assertEqual(saved.read_bytes(), raw_png)
            self.assertEqual(stat.S_IMODE(saved.stat().st_mode), 0o600)
            self.assertEqual(terminal.calls, [("paste_text", shlex.quote(str(saved)))])
        finally:
            AttachTerminal._cleanup_clipboard_images(attach)

    def test_failed_image_only_targets_never_paste_stale_last_copied_text(self) -> None:
        clip = TargetClipboardStub(targets=["image/png"], image=None, raw_by_mime={})
        attach, terminal = make_attach(clip, last_text="STALE_TEXT")
        AttachTerminal._paste_from_selection(attach, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)

        self.assertEqual(terminal.calls, [])
        self.assertEqual(attach._clipboard_image_paths, set())

    def test_plain_text_plus_image_targets_still_prefers_plain_text(self) -> None:
        clip = TargetClipboardStub(
            targets=["UTF8_STRING", "image/png"],
            text="tabular\ttext",
            image=ImageStub(),
        )
        attach, terminal = make_attach(clip)
        AttachTerminal._paste_from_selection(attach, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)

        self.assertEqual(terminal.calls, [("paste_text", "tabular\ttext")])
        self.assertEqual(clip.image_requests, 0)
        self.assertEqual(attach._clipboard_image_paths, set())


if __name__ == "__main__":
    import unittest

    unittest.main()
