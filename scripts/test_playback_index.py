"""Exercise saved seek indexes through the playback example's command line."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from caf_vectors import encode as caf
from channel_vectors import cookie, packet


class PlaybackIndexTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='apac-playback-')
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        executable = 'playback.exe' if os.name == 'nt' else 'playback'
        default = Path(__file__).resolve().parents[1] / 'target/debug/examples' / executable
        self.binary = Path(os.environ.get('PLAYBACK_EXAMPLE', default)).resolve()

    def audio(self, packets):
        path = self.root / 'input.caf'
        silence, _ = packet({}, 1)
        path.write_bytes(caf(cookie(1), [silence] * packets, channels=1)[0])
        return path

    def play(self, source, output, index, *args):
        return subprocess.run(
            [self.binary, source, output, '--index-file', index, '--frames', '1', *args],
            capture_output=True, text=True, encoding='utf-8',
        )

    def test_rejects_index_aliases_of_audio_paths(self):
        source = self.audio(96)
        original = source.read_bytes()
        output = self.root / 'output.f32'
        alias = self.root / 'input-alias'
        os.link(source, alias)
        for index in (source, alias, output):
            with self.subTest(index=index):
                result = self.play(source, output, index, '--index')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('index file must differ', result.stderr)
                self.assertEqual(source.read_bytes(), original)
                self.assertFalse(output.exists())

    def test_saving_preserves_neighboring_files(self):
        source = self.audio(96)
        index = self.root / 'audio.index'
        neighbor = self.root / 'audio.index.tmp'
        neighbor.write_bytes(b'other file')
        output = self.root / 'output.f32'
        result = self.play(source, output, index, '--index')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(index.read_bytes().startswith(b'APACINDX'))
        self.assertEqual(output.read_bytes(), bytes(4))
        self.assertEqual(neighbor.read_bytes(), b'other file')
