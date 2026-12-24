#!/usr/bin/env python3
import contextlib
import importlib.util
import io
import json
import socket
import struct
import tempfile
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    'xgimi_push_apk', Path(__file__).with_name('xgimi-push-apk.py')
)
xgimi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xgimi)


def _enc_len8(n):
    if n >= 0x80:
        return bytes([(n >> 8) | 0x80, n & 0xFF])
    return bytes([n])


def _make_string_pool(strings, utf8=False):
    offsets = []
    data = b''
    flags = 0x100 if utf8 else 0
    for s in strings:
        offsets.append(len(data))
        if utf8:
            b = s.encode('utf-8')
            data += _enc_len8(len(s)) + _enc_len8(len(b)) + b + b'\x00'
        else:
            b = s.encode('utf-16-le')
            data += struct.pack('<H', len(s)) + b + b'\x00\x00'
    header_size = 28
    strings_start = header_size + 4 * len(strings)
    if strings_start % 4:
        strings_start += 4 - (strings_start % 4)
    pad = b'\x00' * (strings_start - (header_size + 4 * len(strings)))
    body = data + b'\x00' * ((-len(data)) % 4)
    size = strings_start + len(body)
    header = struct.pack(
        '<HHIIIIII', 0x0001, header_size, size,
        len(strings), 0, flags, strings_start, 0,
    )
    offsets_bin = b''.join(struct.pack('<I', o) for o in offsets)
    return header + offsets_bin + pad + body


def _make_axml(package_name, utf8=False):
    strings = ['manifest', 'package', package_name]
    sp = _make_string_pool(strings, utf8=utf8)
    attr = struct.pack(
        '<IIIHBBI', 0xFFFFFFFF, 1, 2, 8, 0, 0x03, 2,
    )
    attr_ext = struct.pack(
        '<IIHHHHHH', 0xFFFFFFFF, 0, 20, 20, 1, 0, 0, 0,
    )
    chunk_size = 16 + len(attr_ext) + len(attr)
    node = struct.pack('<HHIII', 0x0102, 16, chunk_size, 1, 0)
    elem = node + attr_ext + attr
    body = sp + elem
    return struct.pack('<HHI', 0x0003, 8, 8 + len(body)) + body


class XgimiPushTests(unittest.TestCase):
    def test_axml_package_utf16(self):
        pkg = xgimi.read_axml_package(_make_axml('org.jellyfin.androidtv'))
        self.assertEqual(pkg, 'org.jellyfin.androidtv')

    def test_axml_package_utf8(self):
        pkg = xgimi.read_axml_package(_make_axml('com.example.demo', utf8=True))
        self.assertEqual(pkg, 'com.example.demo')

    def test_extract_package_from_zip_fallback(self):
        with tempfile.TemporaryDirectory() as td:
            apk = Path(td) / 'demo.apk'
            with zipfile.ZipFile(str(apk), 'w') as zf:
                zf.writestr('AndroidManifest.xml', _make_axml('com.test.zippkg'))
            pkg = xgimi.extract_package_name(str(apk), aapt_tool='/nonexistent/aapt')
            self.assertEqual(pkg, 'com.test.zippkg')

    def test_parse_app_list_response_urlencoded(self):
        obj = {'appList': [{'packageName': 'org.jellyfin.androidtv', 'appName': 'Jellyfin'}]}
        raw = json.dumps(obj).encode('utf-8')
        self.assertEqual(xgimi.parse_app_list_response(raw), obj['appList'])
        quoted = urllib.parse.quote(raw.decode('utf-8')).encode('utf-8')
        self.assertEqual(xgimi.parse_app_list_response(quoted), obj['appList'])
        self.assertIsNone(xgimi.parse_app_list_response(b'not json'))

    def test_payloads(self):
        p = xgimi.build_install_payload('http://192.168.1.10:8000/a.apk', 'com.a', 'a.apk')
        self.assertEqual(p['action'], 30200)
        item = p['customPlay']['playlist'][0]
        self.assertEqual(item['packagename'], 'com.a')
        self.assertEqual(item['url'], 'http://192.168.1.10:8000/a.apk')
        json.dumps(p)
        lp = xgimi.build_launch_payload('com.a')
        self.assertEqual(lp['controlCmd']['data'], 'com.a')
        self.assertEqual(lp['action'], 20000)

    def test_single_file_server_only_serves_target_apk(self):
        with tempfile.TemporaryDirectory() as td:
            apk = Path(td) / '测试 app.apk'
            content = b'PK\x03\x04fake-apk-content'
            apk.write_bytes(content)
            secret = Path(td) / 'secret.txt'
            secret.write_text('do not expose')

            httpd, port = xgimi.start_local_apk_server(str(apk), port=0)
            try:
                url = 'http://127.0.0.1:%d/%s' % (port, urllib.parse.quote(apk.name))
                with urllib.request.urlopen(url, timeout=3) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.headers.get('Content-Type'), 'application/vnd.android.package-archive')
                    self.assertEqual(resp.read(), content)
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen('http://127.0.0.1:%d/secret.txt' % port, timeout=3)
                self.assertEqual(ctx.exception.code, 404)
            finally:
                httpd.shutdown()
                httpd.server_close()

    def test_install_flow_end_to_end_with_fake_projector(self):
        content = b'PK\x03\x04' + b'x' * 4096
        with tempfile.TemporaryDirectory() as td:
            apk = Path(td) / 'demo.apk'
            apk.write_bytes(content)
            pkg_name = 'org.example.e2e'
            httpd, http_port = xgimi.start_local_apk_server(str(apk), port=0, public_name=pkg_name + '.apk')
            self.addCleanup(httpd.server_close)
            self.addCleanup(httpd.shutdown)

            fake = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            fake.bind(('127.0.0.1', 0))
            fake.settimeout(5)
            self.addCleanup(fake.close)
            control_port = fake.getsockname()[1]
            received = []

            def fake_projector():
                data, src = fake.recvfrom(65535)
                msg = json.loads(data.decode('utf-8'))
                received.append(msg)
                item = msg['customPlay']['playlist'][0]
                downloaded = urllib.request.urlopen(item['url'], timeout=5).read()
                self.assertEqual(downloaded, content)
                fake.sendto(json.dumps({
                    'action': xgimi.ACTION_DOWNLOAD_PROGRESS,
                    'downloadInfo': {'progress': 50, 'packagename': item['packagename'], 'savepath': '/sdcard'},
                }).encode('utf-8'), src)
                fake.sendto(json.dumps({
                    'action': xgimi.ACTION_DOWNLOAD_PROGRESS,
                    'downloadInfo': {'progress': 100, 'packagename': item['packagename'], 'savepath': '/sdcard'},
                }).encode('utf-8'), src)
                fake.sendto(json.dumps({
                    'action': 30231,
                    'installInfo': {'packagename': item['packagename'], 'stat': 1},
                }).encode('utf-8'), src)

            t = threading.Thread(target=fake_projector)
            t.start()
            url = 'http://127.0.0.1:%d/%s' % (http_port, pkg_name + '.apk')
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                xgimi.install_apk(
                    '127.0.0.1', url, pkg_name, pkg_name + '.apk',
                    timeout=10, control_port=control_port, callback_port=0, verify_installed=False,
                )
            t.join(timeout=5)
            self.assertFalse(t.is_alive())
            self.assertEqual(len(received), 1, 'install command must be sent once, not spammed')
            self.assertIn('安装成功', buf.getvalue())


if __name__ == '__main__':
    unittest.main()
