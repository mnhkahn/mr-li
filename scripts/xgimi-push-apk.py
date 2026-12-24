#!/usr/bin/python3
"""Push-install or launch Android TV APKs on XGIMI projectors over LAN (stdlib only).

Uses XGIMI's official local vcontrol protocol (reverse-engineered from the official
com.xgimi.zhushou app): the phone/sender starts a local HTTP server for the APK and
sends a JSON VcontrolCmd (action=30200) over UDP 16750; the projector downloads the
APK itself, installs it, and reports download/install callbacks to UDP 16751.

Run with system python (/usr/bin/python3) on macOS if a third-party Python hits
Local Network privacy restrictions (connect_ex returning EHOSTUNREACH).
"""
import argparse
import http.server
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from concurrent.futures import ThreadPoolExecutor

CONTROL_PORT = 16750
CALLBACK_PORT = 16751
APP_LIST_HTTP_PORT = 16741
APP_LIST_PATH = "/data/data/com.xgimi.vcontrol/app_appDatas/list"
ACTION_INSTALL_APK = 30200
ACTION_DOWNLOAD_PROGRESS = 30234
ACTION_INSTALL_RESULT = (30231, 30232)
ACTION_LAUNCH_APP = 20000


def _read_uleb(data, pos):
    value = 0
    shift = 0
    while True:
        b = data[pos]
        pos += 1
        value |= (b & 0x7F) << shift
        if not (b & 0x80):
            return value, pos
        shift += 7


def _decode_len8(data, pos):
    b = data[pos]
    if b & 0x80:
        return ((b & 0x7F) << 8) | data[pos + 1], pos + 2
    return b, pos + 1


def _decode_len16(data, pos):
    (v,) = struct.unpack_from("<H", data, pos)
    if v & 0x8000:
        (v2,) = struct.unpack_from("<H", data, pos + 2)
        return ((v & 0x7FFF) << 16) | v2, pos + 4
    return v, pos + 2


def _parse_string_pool(chunk):
    (header_size,) = struct.unpack_from("<H", chunk, 2)
    string_count, _style_count, flags, strings_start, _styles_start = struct.unpack_from(
        "<IIIII", chunk, 8
    )
    strings = []
    for i in range(string_count):
        (rel_off,) = struct.unpack_from("<I", chunk, header_size + i * 4)
        pos = strings_start + rel_off
        if flags & 0x100:
            _u16_len, pos = _decode_len8(chunk, pos)
            byte_len, pos = _decode_len8(chunk, pos)
            strings.append(chunk[pos:pos + byte_len].decode("utf-8", "replace"))
        else:
            u16_len, pos = _decode_len16(chunk, pos)
            raw = chunk[pos:pos + u16_len * 2]
            strings.append(raw.decode("utf-16-le", "replace"))
    return strings


def _string_at(strings, idx):
    if idx == 0xFFFFFFFF or idx < 0 or idx >= len(strings):
        return None
    return strings[idx]


def read_axml_package(axml_bytes):
    """Extract manifest package attribute from binary AndroidManifest.xml."""
    (xml_type, xml_hdr_size, xml_size) = struct.unpack_from("<HHI", axml_bytes, 0)
    if xml_type != 0x0003:
        return None
    strings = []
    pos = xml_hdr_size
    while pos + 8 <= xml_size:
        ctype, chdr_size, csize = struct.unpack_from("<HHI", axml_bytes, pos)
        if csize < 8:
            break
        chunk = axml_bytes[pos:pos + csize]
        if ctype == 0x0001:
            strings = _parse_string_pool(chunk)
        elif ctype == 0x0102 and chdr_size >= 16 and len(chunk) >= 36:
            _ext_ns, ext_name, attr_start, attr_size, attr_count = struct.unpack_from(
                "<IIHHH", chunk, 16
            )
            elem_name = _string_at(strings, ext_name)
            if elem_name == "manifest":
                base = chdr_size + attr_start
                for i in range(attr_count):
                    aoff = base + i * attr_size
                    if aoff + 20 > len(chunk):
                        break
                    _ans, aname_idx, raw_val, _tsz, _res0, dtype, data_val = struct.unpack_from(
                        "<IIIHBBI", chunk, aoff
                    )
                    if _string_at(strings, aname_idx) == "package":
                        val = _string_at(strings, raw_val)
                        if val is None and dtype == 0x03:
                            val = _string_at(strings, data_val)
                        if val:
                            return val
        pos += csize
    return None


def extract_package_name(apk_path, aapt_tool=None):
    candidates = []
    if aapt_tool:
        candidates.append(aapt_tool)
    else:
        for name in ("aapt2", "aapt"):
            found = shutil.which(name)
            if found:
                candidates.append(found)
        sdk_bt = os.path.expanduser("~/Library/Android/sdk/build-tools")
        if os.path.isdir(sdk_bt):
            for ver in sorted(os.listdir(sdk_bt), reverse=True):
                for name in ("aapt2", "aapt"):
                    p = os.path.join(sdk_bt, ver, name)
                    if os.path.isfile(p) and os.access(p, os.X_OK):
                        candidates.append(p)
    for tool in candidates:
        try:
            out = subprocess.check_output(
                [tool, "dump", "badging", apk_path],
                stderr=subprocess.DEVNULL,
                timeout=20,
            ).decode("utf-8", "replace")
            m = re.search(r"package:\s*name='([^']+)'", out)
            if m:
                return m.group(1)
        except Exception:
            continue
    with zipfile.ZipFile(apk_path) as zf:
        manifest = zf.read("AndroidManifest.xml")
    pkg = read_axml_package(manifest)
    if not pkg:
        raise ValueError("无法从 APK 解析 packageName，请用 --package 指定")
    return pkg


def build_install_payload(download_url, package_name, title):
    return {
        "action": ACTION_INSTALL_APK,
        "msgid": "2",
        "customPlay": {
            "mediatype": 3,
            "type": 0,
            "playlist": [{
                "mimetype": ".apk",
                "packagename": package_name,
                "url": download_url,
                "title": title,
                "issearch": False,
            }],
            "pos": 0,
            "position": 0,
        },
    }


def build_launch_payload(package_name):
    return {
        "action": ACTION_LAUNCH_APP,
        "msgid": "2",
        "controlCmd": {
            "mode": 7,
            "type": 1,
            "delayTime": 0,
            "data": package_name,
        },
    }


def parse_app_list_response(raw_bytes):
    text = raw_bytes.decode("utf-8", "replace").strip()
    if not text:
        return None
    for candidate in (text, urllib.parse.unquote(text)):
        try:
            obj = json.loads(candidate)
            if isinstance(obj, dict) and isinstance(obj.get("appList"), list):
                return obj["appList"]
        except ValueError:
            continue
    return None


def query_installed_apps(host, timeout=5.0):
    url = "http://%s:%d%s" % (host, APP_LIST_HTTP_PORT, APP_LIST_PATH)
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        raw = resp.read()
    apps = parse_app_list_response(raw)
    if apps is None:
        raise ValueError("%s 未返回有效应用列表" % host)
    return apps


def is_xgimi_host(host, timeout=0.8):
    try:
        query_installed_apps(host, timeout=timeout)
        return True
    except Exception:
        return False


def _local_lan_ip(peer_hint=None):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.connect((peer_hint or "192.168.1.1", 80))
        return s.getsockname()[0]
    except Exception:
        return ""
    finally:
        s.close()


def discover_projectors(verbose=False):
    candidates = []
    seen = set()

    def add(ip):
        if ip and ip not in seen and not ip.startswith("224.") and ip != "255.255.255.255":
            seen.add(ip)
            candidates.append(ip)

    lan_ip = _local_lan_ip()
    names = {}

    # SSDP discovery (best effort)
    try:
        msg = (
            "M-SEARCH * HTTP/1.1\r\n"
            "HOST: 239.255.255.250:1900\r\n"
            'MAN: "ssdp:discover"\r\n'
            "MX: 1\r\n"
            "ST: upnp:rootdevice\r\n\r\n"
        ).encode("ascii")
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_UDP)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind(("", 0))
        if lan_ip:
            try:
                sock.setsockopt(
                    socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(lan_ip)
                )
            except OSError:
                pass
        sock.settimeout(0.5)
        for _ in range(2):
            try:
                sock.sendto(msg, ("239.255.255.250", 1900))
            except OSError:
                pass
        end = time.time() + 1.5
        while time.time() < end:
            try:
                data, addr = sock.recvfrom(65535)
            except socket.timeout:
                continue
            except OSError:
                break
            add(addr[0])
            text = data.decode("utf-8", "replace")
            m_loc = re.search(r"(?im)^LOCATION:\s*(\S+)", text)
            if m_loc:
                names[addr[0]] = m_loc.group(1)
        sock.close()
    except OSError:
        pass

    # ARP table (instant, avoids multicast issues)
    try:
        arp_out = subprocess.check_output(["arp", "-an"], timeout=5).decode("utf-8", "replace")
        for ip in re.findall(r"\((\d{1,3}(?:\.\d{1,3}){3})\)", arp_out):
            if ip.startswith(("192.168.", "10.", "172.")):
                add(ip)
    except Exception:
        pass

    def probe_group(ips, workers=64):
        found = []
        with ThreadPoolExecutor(max_workers=workers) as ex:
            for ip, ok in zip(ips, ex.map(is_xgimi_host, ips)):
                if ok:
                    found.append(ip)
        return found

    direct_hits = probe_group(list(candidates)) if candidates else []
    hits = list(direct_hits)
    for ip in hits:
        if ip not in names:
            names[ip] = ""

    if not hits and lan_ip and re.match(r"^\d+\.\d+\.\d+\.\d+$", lan_ip):
        prefix = lan_ip.rsplit(".", 1)[0]
        subnet_ips = ["%s.%d" % (prefix, i) for i in range(1, 255) if i != int(lan_ip.rsplit(".", 1)[1])]
        if verbose:
            print("ARP/SSDP 未发现，扫描子网 %s.0/24 ..." % prefix)
        with ThreadPoolExecutor(max_workers=128) as ex:
            open_ips = list(ex.map(_tcp_port_open, [(ip, APP_LIST_HTTP_PORT) for ip in subnet_ips]))
        tcp_open = [ip for ip, ok in zip(subnet_ips, open_ips) if ok]
        hits = probe_group(tcp_open) if tcp_open else []

    results = []
    for ip in hits:
        fname = _fetch_friendly_name(ip, names.get(ip, ""))
        results.append((ip, fname))
    return results


def _tcp_port_open(item):
    ip, port = item
    s = socket.socket()
    s.settimeout(0.3)
    try:
        return s.connect_ex((ip, port)) == 0
    except OSError:
        return False
    finally:
        s.close()


def _fetch_friendly_name(ip, location):
    if not location:
        for port in (1600,):
            location = "http://%s:%d/" % (ip, port)
    try:
        with urllib.request.urlopen(location, timeout=1.2) as r:
            xml = r.read(8192).decode("utf-8", "replace")
        m = re.search(r"<friendlyName>([^<]+)</friendlyName>", xml)
        if m:
            return m.group(1).strip()
    except Exception:
        pass
    return ""


def resolve_host(host_arg, verbose=False):
    if host_arg:
        return host_arg
    found = discover_projectors(verbose=verbose)
    if not found:
        raise RuntimeError("局域网内未找到极米投影仪，请手动指定 --host <IP>")
    if len(found) > 1:
        listing = ", ".join("%s (%s)" % (ip, name) for ip, name in found)
        raise RuntimeError("发现多台极米设备（%s），请用 --host 指定其中一台" % listing)
    ip, name = found[0]
    print("自动发现极米投影仪：%s%s" % (ip, ("（%s）" % name) if name else ""))
    return ip


def _local_ip_towards(host):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.connect((host, CONTROL_PORT))
        return s.getsockname()[0]
    except OSError:
        return _local_lan_ip(host) or "127.0.0.1"
    finally:
        s.close()


class _SingleFileHandler(http.server.SimpleHTTPRequestHandler):
    served_file = None
    public_name = None

    def handle_one_request(self):
        try:
            super(_SingleFileHandler, self).handle_one_request()
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def guess_type(self, path):
        if str(path).endswith(".apk"):
            return "application/vnd.android.package-archive"
        return super(_SingleFileHandler, self).guess_type(path)

    def translate_path(self, path):
        clean = urllib.parse.unquote(urllib.parse.urlsplit(path).path)
        allowed = ("/", "/" + self.public_name)
        if clean not in allowed:
            return os.path.join(self.served_file + ".missing", "notfound")
        return self.served_file

    def log_message(self, fmt, *args):
        sys.stdout.write("[HTTP] %s %s\n" % (self.client_address[0], fmt % args))
        sys.stdout.flush()


def start_local_apk_server(apk_path, port=0, public_name=None):
    handler = type(
        "BoundApkHandler",
        (_SingleFileHandler,),
        {"served_file": os.path.abspath(apk_path), "public_name": public_name or os.path.basename(apk_path)},
    )
    httpd = http.server.ThreadingHTTPServer(("0.0.0.0", port), handler)
    httpd.daemon_threads = True
    t = threading.Thread(target=httpd.serve_forever, kwargs={"poll_interval": 0.2})
    t.daemon = True
    t.start()
    return httpd, httpd.server_address[1]


def _open_callback_socket(prefer_port=CALLBACK_PORT):
    for port in (prefer_port, 0):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("", port))
            return s
        except OSError:
            s.close()
    raise RuntimeError("无法绑定 UDP 回调端口")


def install_apk(host, download_url, package_name, title, timeout=180, launch=False,
                control_port=CONTROL_PORT, callback_port=CALLBACK_PORT, verify_installed=True):
    payload = json.dumps(
        build_install_payload(download_url, package_name, title), separators=(",", ":")
    ).encode("utf-8")
    sock = _open_callback_socket(prefer_port=callback_port)
    sock.settimeout(1.0)
    last_progress = -1
    got_callback = False
    resent = False
    start_time = time.time()
    success = False
    fail_stat = None
    deadline = start_time + timeout
    try:
        sock.sendto(payload, (host, control_port))
        print("已发送安装指令到 %s: package=%s url=%s" % (host, package_name, download_url), flush=True)
        while time.time() < deadline:
            try:
                data, _addr = sock.recvfrom(65535)
            except socket.timeout:
                data = None
            now = time.time()
            if not got_callback and not resent and now - start_time > 8:
                sock.sendto(payload, (host, control_port))
                resent = True
                print("8 秒内未收到下载回调，补发一次安装指令", flush=True)
            if data is None:
                continue
            got_callback = True
            try:
                msg = json.loads(data.decode("utf-8", "replace"))
            except ValueError:
                continue
            action = msg.get("action")
            if action == ACTION_DOWNLOAD_PROGRESS:
                info = msg.get("downloadInfo") or {}
                prog = info.get("progress")
                if isinstance(prog, int) and prog != last_progress and (prog >= 100 or prog - last_progress >= 5 or last_progress < 0):
                    print("  下载进度：%d%%（保存到 %s）" % (prog, info.get("savepath", "")))
                    last_progress = prog
            elif action in ACTION_INSTALL_RESULT:
                info = msg.get("installInfo") or {}
                if info.get("packagename") and info.get("packagename") != package_name:
                    continue
                stat = info.get("stat")
                if stat == 1:
                    success = True
                    print("投影仪回调安装成功：%s" % (info.get("packagename") or package_name), flush=True)
                    break
                else:
                    fail_stat = stat
                    print("投影仪回调安装未完成：packagename=%s stat=%s" % (info.get("packagename"), stat), flush=True)
                    break
    finally:
        sock.close()

    if not success and fail_stat is None:
        raise RuntimeError("等待安装回调超时（%ds）。若投影仪屏幕上有安装确认框，请按遥控器「确定」后再试" % timeout)

    if not verify_installed:
        if launch:
            launch_app(host, package_name)
        return

    # Verify via installed app list
    verify_deadline = time.time() + 15
    found_app = None
    while time.time() < verify_deadline:
        try:
            apps = query_installed_apps(host, timeout=5)
            for app in apps:
                if app.get("packageName") == package_name:
                    found_app = app
                    break
        except Exception:
            pass
        if found_app:
            break
        time.sleep(2)

    if found_app:
        print(
            "已确认在应用列表中：%s (%s) 版本 %s"
            % (found_app.get("appName"), found_app.get("packageName"), found_app.get("appVersioncode"))
        )
    elif success:
        print("收到安装成功回调，但暂未在应用列表中查到（可稍后执行 list 复查）")
    else:
        raise RuntimeError("安装失败 stat=%s，且应用列表中未找到 %s" % (fail_stat, package_name))

    if launch:
        launch_app(host, package_name)


def launch_app(host, package_name):
    payload = json.dumps(build_launch_payload(package_name), separators=(",", ":")).encode("utf-8")
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        for _ in range(2):
            sock.sendto(payload, (host, CONTROL_PORT))
            time.sleep(0.15)
    finally:
        sock.close()
    print("已发送启动指令到 %s：%s" % (host, package_name))


def cmd_install(args):
    local_server = None
    download_url = args.url
    package_name = args.package
    apk_path = args.apk

    is_remote_url = bool(apk_path and apk_path.startswith(("http://", "https://")))
    host = resolve_host(args.host, verbose=args.verbose)

    if not package_name:
        if apk_path and not is_remote_url:
            if not os.path.isfile(apk_path):
                raise RuntimeError("APK 文件不存在：%s" % apk_path)
            package_name = extract_package_name(apk_path)
            print("解析到包名：%s" % package_name)
        else:
            raise RuntimeError("使用 URL 直链时无法本地解析包名，请用 --package 指定包名")

    if not download_url:
        if not apk_path or is_remote_url:
            download_url = apk_path
        else:
            if not os.path.isfile(apk_path):
                raise RuntimeError("APK 文件不存在：%s" % apk_path)
            local_ip = _local_ip_towards(host)
            public_name = package_name + ".apk"
            local_server, port = start_local_apk_server(apk_path, port=args.port, public_name=public_name)
            download_url = "http://%s:%d/%s" % (local_ip, port, public_name)
            print("临时下载服务已启动：%s" % download_url)

    title = os.path.basename(urllib.parse.unquote(urllib.parse.urlsplit(download_url).path)) or "push.apk"
    try:
        install_apk(
            host,
            download_url,
            package_name,
            title,
            timeout=args.timeout,
            launch=args.launch,
        )
    finally:
        if local_server is not None:
            local_server.shutdown()
            local_server.server_close()
            print("临时下载服务已关闭")


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="通过极米局域网 vcontrol 协议推送安装 / 启动 APK（无需 U 盘、无需开 ADB）"
    )
    sub = parser.add_subparsers(dest="cmd")

    p_disc = sub.add_parser("discover", help="自动发现局域网内的极米投影仪")
    p_disc.add_argument("--verbose", action="store_true")

    p_list = sub.add_parser("list", help="列出投影仪已安装应用")
    p_list.add_argument("--host", help="投影仪 IP（不填则自动发现）")
    p_list.add_argument("--user-only", action="store_true", help="只显示非系统应用")

    p_install = sub.add_parser("install", help="推送安装 APK")
    p_install.add_argument("apk", help="本地 APK 路径，或已可访问的 http(s) 下载链接")
    p_install.add_argument("--host", help="投影仪 IP（不填则自动发现唯一一台）")
    p_install.add_argument("--package", help="包名（默认从本地 APK 的 AndroidManifest.xml 解析）")
    p_install.add_argument("--url", help="指定投影仪下载用的 HTTP URL（跳过脚本自带的临时 HTTP 服务）")
    p_install.add_argument("--port", type=int, default=0, help="临时 HTTP 服务端口（默认随机可用端口）")
    p_install.add_argument("--timeout", type=int, default=180, help="等待下载与安装回调的超时秒数（默认 180）")
    p_install.add_argument("--launch", action="store_true", help="安装成功后立即在投影仪上启动该应用")
    p_install.add_argument("--verbose", action="store_true")

    p_launch = sub.add_parser("launch", help="按包名在投影仪上启动应用")
    p_launch.add_argument("package", help="应用包名，如 org.jellyfin.androidtv")
    p_launch.add_argument("--host", help="投影仪 IP（不填则自动发现唯一一台）")
    p_launch.add_argument("--verbose", action="store_true")

    args = parser.parse_args(argv)
    if not args.cmd:
        parser.print_help()
        return 2

    try:
        if args.cmd == "discover":
            found = discover_projectors(verbose=args.verbose)
            if not found:
                print("未发现极米投影仪")
                return 1
            for ip, name in found:
                print("%-16s %s" % (ip, name or ""))
            return 0
        if args.cmd == "list":
            host = resolve_host(args.host, verbose=getattr(args, "verbose", False))
            apps = query_installed_apps(host)
            apps = sorted(apps, key=lambda a: (bool(a.get("systemApp")), a.get("packageName", "")))
            for a in apps:
                if args.user_only and a.get("systemApp"):
                    continue
                tag = "sys" if a.get("systemApp") else "usr"
                print("%s\t%-40s\t%s\t%s" % (tag, a.get("packageName"), a.get("appVersioncode"), a.get("appName")))
            return 0
        if args.cmd == "install":
            cmd_install(args)
            return 0
        if args.cmd == "launch":
            host = resolve_host(args.host, verbose=args.verbose)
            launch_app(host, args.package)
            return 0
    except Exception as exc:
        sys.stderr.write("错误：%s\n" % exc)
        return 1
    return 2


if __name__ == "__main__":
    sys.exit(main())
