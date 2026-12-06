"""Find the projector on the LAN when the configured host stops answering."""
import asyncio
import ipaddress
import json
import re
from urllib.parse import unquote

HOST_PATTERN = re.compile(r'[A-Za-z0-9][A-Za-z0-9.-]*')
LIST_PATH = '/data/data/com.xgimi.vcontrol/app_appDatas/list'
PROBE_PORT = 16741
PROBE_TIMEOUT = 0.35
VERIFY_TIMEOUT = 2.0
SCAN_CONCURRENCY = 48


def subnet_of(host):
    """Derive the /24 sweep range from the configured projector address."""
    if not isinstance(host, str) or not HOST_PATTERN.fullmatch(host):
        return None
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return None
    if address.version != 4:
        return None
    return str(ipaddress.ip_network(f'{address}/24', strict=False))


def is_projector_list(text):
    """Recognize the app-catalog response regardless of firmware encoding."""
    try:
        value = json.loads(text)
    except json.JSONDecodeError:
        try:
            value = json.loads(unquote(text))
        except (json.JSONDecodeError, ValueError):
            return False
    items = value.get('appList') if isinstance(value, dict) else None
    return isinstance(items, list) and bool(items)


async def _probe_open(target, timeout=PROBE_TIMEOUT):
    writer = None
    try:
        async with asyncio.timeout(timeout):
            _, writer = await asyncio.open_connection(*target)
            writer.close()
            await writer.wait_closed()
        return True
    except (OSError, TimeoutError):
        if writer is not None:
            writer.close()
        return False


async def verify_host(target):
    """Confirm the host serves an XGIMI app catalog on the probe port."""
    writer = None
    chunks = []
    try:
        async with asyncio.timeout(VERIFY_TIMEOUT):
            reader, writer = await asyncio.open_connection(*target)
            host = target[0]
            writer.write(f'GET {LIST_PATH} HTTP/1.0\r\nHost: {host}\r\n\r\n'.encode())
            while True:
                chunk = await reader.read(16384)
                if not chunk:
                    break
                chunks.append(chunk)
                if sum(map(len, chunks)) > 1024 * 1024:
                    break
    except (OSError, TimeoutError):
        return False
    finally:
        if writer is not None:
            writer.close()
    raw = b''.join(chunks)
    for sep in (b'\r\n\r\n', b'\n\n'):
        _, found, body = raw.partition(sep)
        if found:
            return is_projector_list(body.decode('utf-8', 'replace'))
    return False


async def find_projector(targets):
    """Return the verified projector (host, port) pairs among the given targets."""
    gate = asyncio.Semaphore(SCAN_CONCURRENCY)

    async def probe(target):
        async with gate:
            return target, await _probe_open(target)

    open_targets = [t for t, ok in await asyncio.gather(*(probe(t) for t in targets)) if ok]
    verdicts = await asyncio.gather(*(verify_host(t) for t in open_targets))
    return [t for t, ok in zip(open_targets, verdicts) if ok]


def sweep_targets(subnet, port=PROBE_PORT):
    return [(str(a), port) for a in ipaddress.ip_network(subnet).hosts()]


async def scan_subnet(subnet):
    return await find_projector(sweep_targets(subnet))
