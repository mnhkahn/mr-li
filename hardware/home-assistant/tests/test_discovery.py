"""Run with any Python 3.11+: discovery fingerprinting and LAN sweep use only the stdlib."""
import http.server
import importlib.util
import json
from pathlib import Path
import socket
import threading
import unittest
from urllib.parse import quote

path = Path(__file__).parents[1] / 'custom_components/xgimi_apps/discover.py'
spec = importlib.util.spec_from_file_location('xgimi_discovery', path)
discover = importlib.util.module_from_spec(spec)
spec.loader.exec_module(discover)


class CatalogHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != discover.LIST_PATH:
            self.send_response(404)
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        body = json.dumps({'appList': [{'appName': '云视听极光', 'packageName': 'com.ktcp.tvvideo'}]}).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class SubnetTests(unittest.TestCase):
    def test_ipv4_configured_host_derives_sweep_range(self):
        self.assertEqual(discover.subnet_of('192.168.1.11'), '192.168.1.0/24')
        self.assertEqual(discover.subnet_of('10.0.0.254'), '10.0.0.0/24')

    def test_hostname_and_garbage_derive_nothing(self):
        self.assertIsNone(discover.subnet_of('projector.local'))
        self.assertIsNone(discover.subnet_of('host/path'))
        self.assertIsNone(discover.subnet_of('::1'))


class CatalogCheckTests(unittest.TestCase):
    def test_plain_and_urlencoded_catalogs_recognized(self):
        raw = json.dumps({'appList': [{'appName': 'x', 'packageName': 'a.b'}]}, ensure_ascii=False)
        self.assertTrue(discover.is_projector_list(raw))
        self.assertTrue(discover.is_projector_list(quote(raw)))

    def test_wrong_shapes_rejected(self):
        self.assertFalse(discover.is_projector_list('{}'))
        self.assertFalse(discover.is_projector_list(json.dumps({'appList': []})))
        self.assertFalse(discover.is_projector_list('not json'))


class ScanTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.httpd = http.server.ThreadingHTTPServer(('127.0.0.1', 0), CatalogHandler)
        self.catalog_port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
        self.silent = socket.socket()
        self.silent.bind(('127.0.0.1', 0))
        self.silent.listen(1)
        self.silent_port = self.silent.getsockname()[1]

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.silent.close()

    async def test_scan_finds_only_the_real_projector(self):
        targets = [('127.0.0.1', self.catalog_port), ('127.0.0.1', self.silent_port), ('127.0.0.1', 1)]
        found = await discover.find_projector(targets)
        self.assertEqual(found, [('127.0.0.1', self.catalog_port)])

    async def test_subnet_sweep_targets_probe_port(self):
        self.assertEqual(
            discover.sweep_targets('192.168.1.0/24')[:3],
            [('192.168.1.1', discover.PROBE_PORT), ('192.168.1.2', discover.PROBE_PORT), ('192.168.1.3', discover.PROBE_PORT)])


if __name__ == '__main__':
    unittest.main()
