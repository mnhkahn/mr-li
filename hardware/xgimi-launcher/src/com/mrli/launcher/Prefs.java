package com.mrli.launcher;

import android.content.Context;
import android.content.SharedPreferences;

public final class Prefs {
    public static final String DEFAULT_SERVER_URL = "http://192.168.1.12:18081";

    private static final String NAME = "mrli_launcher_prefs";
    private static final String KEY_SERVER_URL = "server_url";
    private static final String KEY_CACHED_HOME = "cached_home_json";
    private static final String KEY_FOCUS_COMPONENT = "focus_component";
    private static final String KEY_FOCUS_LABEL = "focus_label";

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

    public static String getPinnedFocusComponent(Context ctx) {
        return sp(ctx).getString(KEY_FOCUS_COMPONENT, "");
    }

    public static String getPinnedFocusLabel(Context ctx) {
        return sp(ctx).getString(KEY_FOCUS_LABEL, "");
    }

    public static void setPinnedFocus(Context ctx, String componentFlat, String label) {
        sp(ctx).edit()
                .putString(KEY_FOCUS_COMPONENT, componentFlat == null ? "" : componentFlat)
                .putString(KEY_FOCUS_LABEL, label == null ? "" : label)
                .apply();
    }
}
