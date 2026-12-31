package com.mrli.launcher;

import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Color;

import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.NetworkInterface;
import java.net.URL;
import java.util.Enumeration;

public final class MrLiApi {
    public static final String BING_WALLPAPER_URL = "https://www.cyeam.com/bing";
    private static final int CONNECT_TIMEOUT_MS = 3000;
    private static final int READ_TIMEOUT_MS = 6000;
    private static final long WALLPAPER_TTL_MS = 6L * 60L * 60L * 1000L;

    public static final class WallpaperResult {
        public final Bitmap bitmap;
        public final float luminance;

        public WallpaperResult(Bitmap bitmap, float luminance) {
            this.bitmap = bitmap;
            this.luminance = luminance;
        }
    }

    public static final class FetchResult {
        public final String rawJson;
        public final HomeState state;
        public final boolean usedTvEndpoint;

        public FetchResult(String rawJson, HomeState state, boolean usedTvEndpoint) {
            this.rawJson = rawJson;
            this.state = state;
            this.usedTvEndpoint = usedTvEndpoint;
        }
    }

    public static final class ActionResult {
        public final boolean ok;
        public final String message;
        public final String stateJson;
        public final HomeState state;

        public ActionResult(boolean ok, String message, String stateJson, HomeState state) {
            this.ok = ok;
            this.message = message;
            this.stateJson = stateJson;
            this.state = state;
        }
    }

    private MrLiApi() {}

    public static FetchResult fetchHome(String baseUrl, boolean forceRefresh) throws Exception {
        String tvPath = forceRefresh ? "/tv/api/refresh" : "/tv/api/home";
        String method = forceRefresh ? "POST" : "GET";
        HttpResponse tvResp = request(baseUrl + tvPath, method, forceRefresh ? "{}" : null);
        if (tvResp.code >= 200 && tvResp.code < 300) {
            HomeState st = HomeState.parse(tvResp.body, true);
            return new FetchResult(tvResp.body, st, true);
        }
        if (tvResp.code == 404) {
            // Graceful fallback for older running mr-li instances that only expose /kindle/api/state
            String kPath = forceRefresh ? "/kindle/api/refresh" : "/kindle/api/state";
            HttpResponse kResp = request(baseUrl + kPath, method, forceRefresh ? "{}" : null);
            if (kResp.code >= 200 && kResp.code < 300) {
                HomeState st = HomeState.parse(kResp.body, true);
                return new FetchResult(kResp.body, st, false);
            }
            throw new Exception("HTTP " + kResp.code);
        }
        throw new Exception("HTTP " + tvResp.code);
    }

    public static ActionResult executeAction(String baseUrl, String slotId, boolean useTvEndpoint) throws Exception {
        JSONObject req = new JSONObject();
        req.put("id", slotId);
        String path = useTvEndpoint ? "/tv/api/action" : "/kindle/api/action";
        HttpResponse resp = request(baseUrl + path, "POST", req.toString());
        if (resp.code == 404 && useTvEndpoint) {
            resp = request(baseUrl + "/kindle/api/action", "POST", req.toString());
        }
        if (resp.code < 200 || resp.code >= 300) {
            throw new Exception("HTTP " + resp.code);
        }
        JSONObject obj = new JSONObject(resp.body);
        boolean ok = obj.optBoolean("ok", false);
        String message = obj.optString("message", ok ? "已执行" : "执行失败");
        JSONObject stateObj = obj.optJSONObject("state");
        String stateJson = stateObj != null ? stateObj.toString() : null;
        HomeState parsed = stateJson != null ? HomeState.parse(stateJson, true) : null;
        return new ActionResult(ok, message, stateJson, parsed);
    }

    public static String requestPlay(String baseUrl, String itemId, long resumeTicks) throws Exception {
        JSONObject req = new JSONObject();
        req.put("item_id", itemId);
        req.put("resume_ticks", resumeTicks);
        HttpResponse resp = request(baseUrl + "/tv/api/play", "POST", req.toString());
        if (resp.code >= 200 && resp.code < 300) {
            JSONObject obj = new JSONObject(resp.body);
            return obj.optString("message", "");
        }
        return "";
    }

    /**
     * Registers (or disables) server-side LAN wake auto-launch on mr-li so whenever the
     * projector wakes from standby or cold boot, mr-li sends a single vcontrol launch packet.
     */
    public static void syncAutoLaunch(String baseUrl, boolean enabled, String localIp) {
        try {
            JSONObject req = new JSONObject();
            req.put("enabled", enabled);
            if (localIp != null && !localIp.isEmpty()) {
                req.put("host", localIp);
            }
            request(baseUrl + "/tv/api/auto-launch", "POST", req.toString());
        } catch (Exception ignored) {
        }
    }

    public static String getLocalLanIpv4() {
        try {
            Enumeration<NetworkInterface> ifs = NetworkInterface.getNetworkInterfaces();
            while (ifs != null && ifs.hasMoreElements()) {
                NetworkInterface ni = ifs.nextElement();
                if (!ni.isUp() || ni.isLoopback()) continue;
                Enumeration<InetAddress> addrs = ni.getInetAddresses();
                while (addrs.hasMoreElements()) {
                    InetAddress addr = addrs.nextElement();
                    if (addr instanceof Inet4Address && !addr.isLoopbackAddress() && addr.isSiteLocalAddress()) {
                        return addr.getHostAddress();
                    }
                }
            }
        } catch (Exception ignored) {
        }
        return "";
    }

    public static Bitmap fetchPoster(String baseUrl, String posterPath, String cacheKey, File cacheDir) {
        if (posterPath == null || posterPath.isEmpty()) return null;
        File dir = new File(cacheDir, "posters");
        if (!dir.exists()) {
            //noinspection ResultOfMethodCallIgnored
            dir.mkdirs();
        }
        File diskFile = new File(dir, cacheKey.replaceAll("[^a-zA-Z0-9_-]", "_") + ".img");
        BitmapFactory.Options opts = new BitmapFactory.Options();
        opts.inPreferredConfig = Bitmap.Config.RGB_565; // Half RAM & faster upload on 2GB TV
        if (diskFile.exists() && diskFile.length() > 0) {
            Bitmap cached = BitmapFactory.decodeFile(diskFile.getAbsolutePath(), opts);
            if (cached != null) return cached;
        }

        String fullUrl = posterPath.startsWith("http://") || posterPath.startsWith("https://")
                ? posterPath
                : baseUrl + posterPath;
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(fullUrl).openConnection();
            conn.setConnectTimeout(CONNECT_TIMEOUT_MS);
            conn.setReadTimeout(READ_TIMEOUT_MS);
            conn.setRequestMethod("GET");
            if (conn.getResponseCode() != 200) return null;
            byte[] data = readAllBytes(conn.getInputStream());
            if (data.length == 0) return null;
            Bitmap bmp = BitmapFactory.decodeByteArray(data, 0, data.length, opts);
            if (bmp != null) {
                File tmp = new File(dir, diskFile.getName() + ".tmp");
                FileOutputStream fos = new FileOutputStream(tmp);
                try {
                    fos.write(data);
                } finally {
                    fos.close();
                }
                //noinspection ResultOfMethodCallIgnored
                tmp.renameTo(diskFile);
            }
            return bmp;
        } catch (Exception ignored) {
            return null;
        } finally {
            if (conn != null) conn.disconnect();
        }
    }

    public static WallpaperResult loadCachedWallpaper(File cacheDir, int maxW, int maxH) {
        File f = new File(cacheDir, "wallpaper_bing.img");
        if (!f.exists() || f.length() == 0) return null;
        Bitmap bmp = decodeScaledRgb565(f, maxW, maxH);
        if (bmp == null) return null;
        return new WallpaperResult(bmp, estimateLuminance(bmp));
    }

    public static boolean isWallpaperStale(File cacheDir) {
        File f = new File(cacheDir, "wallpaper_bing.img");
        if (!f.exists() || f.length() == 0) return true;
        return (System.currentTimeMillis() - f.lastModified()) > WALLPAPER_TTL_MS;
    }

    /**
     * Fetches Bing daily wallpaper from https://www.cyeam.com/bing (with fallback to
     * mr-li LAN proxy /tv/api/wallpaper in case older Android TLS store rejects HTTPS),
     * saves atomically to disk, and decodes to RGB_565 at screen-bounded resolution.
     */
    public static WallpaperResult fetchWallpaper(String baseUrl, File cacheDir, int maxW, int maxH) {
        String[] urls = new String[] {
                BING_WALLPAPER_URL,
                baseUrl + "/tv/api/wallpaper"
        };
        for (String url : urls) {
            byte[] data = downloadBytes(url, 5000, 8000);
            if (data == null || data.length < 1024) continue;
            File diskFile = new File(cacheDir, "wallpaper_bing.img");
            File tmp = new File(cacheDir, "wallpaper_bing.tmp");
            try {
                FileOutputStream fos = new FileOutputStream(tmp);
                try {
                    fos.write(data);
                } finally {
                    fos.close();
                }
                Bitmap bmp = decodeScaledRgb565(tmp, maxW, maxH);
                if (bmp != null) {
                    //noinspection ResultOfMethodCallIgnored
                    tmp.renameTo(diskFile);
                    return new WallpaperResult(bmp, estimateLuminance(bmp));
                }
                //noinspection ResultOfMethodCallIgnored
                tmp.delete();
            } catch (Exception ignored) {
            }
        }
        return null;
    }

    private static byte[] downloadBytes(String urlStr, int connectMs, int readMs) {
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(urlStr).openConnection();
            conn.setInstanceFollowRedirects(true);
            conn.setConnectTimeout(connectMs);
            conn.setReadTimeout(readMs);
            conn.setRequestMethod("GET");
            conn.setRequestProperty("User-Agent", "MrLiLauncher/1.3");
            if (conn.getResponseCode() != 200) return null;
            return readAllBytes(conn.getInputStream());
        } catch (Exception ignored) {
            return null;
        } finally {
            if (conn != null) conn.disconnect();
        }
    }

    private static Bitmap decodeScaledRgb565(File file, int maxW, int maxH) {
        try {
            BitmapFactory.Options bounds = new BitmapFactory.Options();
            bounds.inJustDecodeBounds = true;
            BitmapFactory.decodeFile(file.getAbsolutePath(), bounds);
            int sample = 1;
            if (bounds.outWidth > 0 && bounds.outHeight > 0 && maxW > 0 && maxH > 0) {
                while ((bounds.outWidth / (sample * 2)) >= maxW
                        && (bounds.outHeight / (sample * 2)) >= maxH) {
                    sample *= 2;
                }
            }
            BitmapFactory.Options opts = new BitmapFactory.Options();
            opts.inSampleSize = sample;
            opts.inPreferredConfig = Bitmap.Config.RGB_565;
            return BitmapFactory.decodeFile(file.getAbsolutePath(), opts);
        } catch (Throwable ignored) {
            return null;
        }
    }

    /** Fast 12x8 grid luminance sampling (< 1ms) for automatic scrim adaptation. */
    private static float estimateLuminance(Bitmap bmp) {
        int w = bmp.getWidth();
        int h = bmp.getHeight();
        if (w <= 0 || h <= 0) return 0.45f;
        int cols = 12;
        int rows = 8;
        float sum = 0f;
        int count = 0;
        for (int r = 0; r < rows; r++) {
            int y = Math.min(h - 1, (h * (r * 2 + 1)) / (rows * 2));
            for (int c = 0; c < cols; c++) {
                int x = Math.min(w - 1, (w * (c * 2 + 1)) / (cols * 2));
                int px = bmp.getPixel(x, y);
                float lum = (0.299f * Color.red(px) + 0.587f * Color.green(px) + 0.114f * Color.blue(px)) / 255f;
                sum += lum;
                count++;
            }
        }
        return count > 0 ? (sum / count) : 0.45f;
    }

    private static final class HttpResponse {
        final int code;
        final String body;

        HttpResponse(int code, String body) {
            this.code = code;
            this.body = body;
        }
    }

    private static HttpResponse request(String urlStr, String method, String jsonBody) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(urlStr).openConnection();
        try {
            conn.setConnectTimeout(CONNECT_TIMEOUT_MS);
            conn.setReadTimeout(READ_TIMEOUT_MS);
            conn.setRequestMethod(method);
            conn.setRequestProperty("Accept", "application/json");
            if (jsonBody != null) {
                conn.setDoOutput(true);
                conn.setRequestProperty("Content-Type", "application/json; charset=utf-8");
                byte[] out = jsonBody.getBytes("UTF-8");
                conn.setFixedLengthStreamingMode(out.length);
                OutputStream os = conn.getOutputStream();
                try {
                    os.write(out);
                } finally {
                    os.close();
                }
            }
            int code = conn.getResponseCode();
            InputStream is = (code >= 200 && code < 400) ? conn.getInputStream() : conn.getErrorStream();
            String body = is != null ? new String(readAllBytes(is), "UTF-8") : "";
            return new HttpResponse(code, body);
        } finally {
            conn.disconnect();
        }
    }

    private static byte[] readAllBytes(InputStream is) throws Exception {
        try {
            ByteArrayOutputStream bos = new ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            int n;
            while ((n = is.read(buf)) != -1) {
                bos.write(buf, 0, n);
            }
            return bos.toByteArray();
        } finally {
            is.close();
        }
    }
}
