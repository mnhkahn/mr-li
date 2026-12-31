package com.mrli.launcher;

import android.content.Context;
import android.content.SharedPreferences;

import org.json.JSONObject;

import java.util.HashMap;
import java.util.Iterator;
import java.util.Map;

public final class Prefs {
    public static final String DEFAULT_SERVER_URL = "http://192.168.1.12:18081";

    private static final String NAME = "mrli_launcher_prefs";
    private static final String KEY_SERVER_URL = "server_url";
    private static final String KEY_CACHED_HOME = "cached_home_json";
    private static final String KEY_APP_COUNTS = "app_launch_counts";
    private static final String KEY_AUTO_START = "auto_start_on_boot";

    private Prefs() {}

    private static SharedPreferences sp(Context ctx) {
        return ctx.getSharedPreferences(NAME, Context.MODE_PRIVATE);
    }

    public static String getServerUrl(Context ctx) {
        String raw = sp(ctx).getString(KEY_SERVER_URL, DEFAULT_SERVER_URL);
        if (raw == null || raw.trim().isEmpty()) {
            return DEFAULT_SERVER_URL;
        }
        return normalizeUrl(raw);
    }

    public static void setServerUrl(Context ctx, String url) {
        sp(ctx).edit().putString(KEY_SERVER_URL, normalizeUrl(url)).apply();
    }

    public static String normalizeUrl(String raw) {
        if (raw == null) return DEFAULT_SERVER_URL;
        String s = raw.trim();
        if (s.isEmpty()) return DEFAULT_SERVER_URL;
        if (!s.startsWith("http://") && !s.startsWith("https://")) {
            s = "http://" + s;
        }
        while (s.endsWith("/")) {
            s = s.substring(0, s.length() - 1);
        }
        return s;
    }

    public static String getCachedHomeJson(Context ctx) {
        return sp(ctx).getString(KEY_CACHED_HOME, null);
    }

    public static void setCachedHomeJson(Context ctx, String json) {
        sp(ctx).edit().putString(KEY_CACHED_HOME, json).apply();
    }

    public static Map<String, Integer> getAppLaunchCounts(Context ctx) {
        Map<String, Integer> map = new HashMap<String, Integer>();
        String raw = sp(ctx).getString(KEY_APP_COUNTS, null);
        if (raw == null || raw.isEmpty()) return map;
        try {
            JSONObject obj = new JSONObject(raw);
            Iterator<String> it = obj.keys();
            while (it.hasNext()) {
                String k = it.next();
                int v = obj.optInt(k, 0);
                if (v > 0) map.put(k, v);
            }
        } catch (Exception ignored) {
        }
        return map;
    }

    public static int recordAppLaunch(Context ctx, String packageName) {
        if (packageName == null || packageName.isEmpty()) return 0;
        Map<String, Integer> map = getAppLaunchCounts(ctx);
        int next = (map.containsKey(packageName) ? map.get(packageName) : 0) + 1;
        map.put(packageName, next);
        saveAppLaunchCounts(ctx, map);
        return next;
    }

    public static boolean isAutoStartEnabled(Context ctx) {
        return sp(ctx).getBoolean(KEY_AUTO_START, true);
    }

    public static void setAutoStartEnabled(Context ctx, boolean enabled) {
        sp(ctx).edit().putBoolean(KEY_AUTO_START, enabled).apply();
    }

    public static void clearAppLaunchCounts(Context ctx) {
        sp(ctx).edit().remove(KEY_APP_COUNTS).apply();
    }

    private static void saveAppLaunchCounts(Context ctx, Map<String, Integer> map) {
        JSONObject obj = new JSONObject();
        try {
            for (Map.Entry<String, Integer> e : map.entrySet()) {
                obj.put(e.getKey(), e.getValue());
            }
        } catch (Exception ignored) {
        }
        sp(ctx).edit().putString(KEY_APP_COUNTS, obj.toString()).apply();
    }
}
