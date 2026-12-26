"""Measure authenticated API latency against tests/scale.sql data."""
import base64
import http.cookiejar
import json
import os
import statistics
import time
import urllib.request

base = os.environ.get("TEST_URL", "http://127.0.0.1:3101")
rows = int(os.environ.get("HARNESS_SCALE_ROWS", "2000000"))
filename_matches = max(0, 1 + (rows - 5671) // 10000)
client = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
credentials = json.dumps({"password": os.environ.get("TEST_PASSWORD", "test-only-gallery-password")}).encode()
login = urllib.request.Request(base + "/api/login", data=credentials, headers={
    "Content-Type": "application/json", "X-Gallery-Request": "1",
})
with client.open(login, timeout=10):
    pass

def media_cursor(media_id):
    """A default-order /api/media cursor: URL-safe base64 of the JSON token."""
    payload = json.dumps({"k": "media_default", "id": media_id}, separators=(",", ":")).encode()
    return base64.urlsafe_b64encode(payload).decode().rstrip("=")

for label, query in [
    ("media", ""),
    ("common person", "person=1"),
    ("common tag", "tags=10001"),
    ("two tags", "tags=10001,10002"),
    ("person and two tags", "person=1&tags=10001,10002"),
    ("filename", "q=Photo%205671"),
    ("deep cursor page", f"tags=10001,10002&cursor={media_cursor(min(500000, rows // 4))}"),
]:
    timings = []
    for _ in range(24):
        start = time.perf_counter()
        with client.open(base + "/api/media?" + query, timeout=15) as result:
            page = json.load(result)
        timings.append((time.perf_counter() - start) * 1000)
        if label == "filename" and filename_matches <= 72:
            assert len(page["items"]) == filename_matches and page["next"] is None, label
        else:
            assert len(page["items"]) == 72 and page["next"] is not None, label
    ordered = sorted(timings)
    print(f"{label}: Median {statistics.median(timings):.1f} ms, p95 {ordered[22]:.1f} ms")

def measure(label, path, check):
    timings = []
    page = None
    for _ in range(24):
        start = time.perf_counter()
        with client.open(base + path, timeout=15) as result:
            page = json.load(result)
        timings.append((time.perf_counter() - start) * 1000)
        check(label, page)
    ordered = sorted(timings)
    print(f"{label}: Median {statistics.median(timings):.1f} ms, p95 {ordered[22]:.1f} ms")
    return page

def check_site_entry(label, page):
    assert len(page["items"]) == 20 and page["next"] is None, label
    assert any(item["album_count"] > 0 for item in page["items"]), label

sites = measure("sites directory", "/api/sites?limit=72", check_site_entry)
site_id = next(item["id"] for item in sites["items"] if item["album_count"] > 0)

def check_people_entry(label, page):
    assert len(page["items"]) == 72 and page["next"] is not None, label
    assert any(item["album_count"] > 0 for item in page["items"]), label

measure("people directory", "/api/tags?scope=person&limit=72", check_people_entry)

def check_site_albums(label, page):
    assert len(page["items"]) == 72 and page["next"] is not None, label

albums = measure("site albums", f"/api/sites/{site_id}/albums?limit=72", check_site_albums)

# Cover selection is a separate request per visible card. The worker is
# stopped in this profile, so missing previews must remain queued.
album_ids = [item["id"] for item in albums["items"][:24]]
for label in ("album covers (first lookup)", "album covers (repeat lookup)"):
    timings = []
    for album_id in album_ids:
        start = time.perf_counter()
        with client.open(base + f"/api/tags/{album_id}/cover", timeout=15) as result:
            assert result.status == 202, label
            assert json.load(result)["state"] == "queued", label
        timings.append((time.perf_counter() - start) * 1000)
    ordered = sorted(timings)
    print(f"{label}: Median {statistics.median(timings):.1f} ms, p95 {ordered[22]:.1f} ms")

