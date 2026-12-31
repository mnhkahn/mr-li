package com.mrli.launcher;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.graphics.drawable.Drawable;
import android.provider.Settings;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

public final class XgimiHelper {
    public static final String PKG_JELLYFIN = "org.jellyfin.androidtv";

    /** Preferred top-row order tailored to installed apps on the XGIMI projector. */
    private static final List<String> PINNED_ORDER = Arrays.asList(
            "com.ktcp.tvvideo",           // 1. 云视听极光
            "com.gitvjimi.video",         // 2. 银河奇异果
            "com.hunantv.license",        // 3. 芒果TV
            "com.xiaodianshi.tv.yst",     // 云视听小电视
            "com.newtv.cboxtv",           // 央视频TV
            "com.vst.live",               // 小薇直播
            "cn.miguvideo.migutv",        // 咪视界
            "com.cibn.tv",                // CIBN酷喵
            "com.hpplay.happyplay.aw",    // 乐播投屏
            "com.baidu.netdisk.tv",       // 百度网盘
            PKG_JELLYFIN                  // Jellyfin 放最后
    );

    /** Candidate packages for XGIMI projection / focus / keystone settings. */
    private static final String[] XGIMI_SETTINGS_PACKAGES = new String[] {
            "com.xgimi.setting",
            "com.android.newsettings",
            "com.xgimi.projector",
            "com.xgimi.autokst",
            "com.xgimi.keystone",
            "com.xgimi.settings"
    };

    public static final class AppEntry {
        public final String packageName;
        public final String label;
        public final Drawable icon;
        public final boolean isSystem;

        public AppEntry(String packageName, String label, Drawable icon, boolean isSystem) {
            this.packageName = packageName;
            this.label = label;
            this.icon = icon;
            this.isSystem = isSystem;
        }
    }

    public static final class ActivityCandidate {
        public final String packageName;
        public final String className;
        public final String label;

        public ActivityCandidate(String packageName, String className, String label) {
            this.packageName = packageName;
            this.className = className;
            this.label = label;
        }

        public String flatName() {
            return packageName + "/" + className;
        }

        public String displayText() {
            String shortCls = className;
            if (shortCls.startsWith(packageName)) {
                shortCls = shortCls.substring(packageName.length());
            }
            if (label != null && !label.isEmpty() && !label.equals(shortCls)) {
                return label + "  (" + packageName + shortCls + ")";
            }
            return packageName + shortCls;
        }
    }

    private XgimiHelper() {}

    public static List<AppEntry> loadAllLaunchableApps(Context ctx) {
        PackageManager pm = ctx.getPackageManager();
        String selfPkg = ctx.getPackageName();
        Map<String, ResolveInfo> merged = new LinkedHashMap<String, ResolveInfo>();

        String[] categories = new String[] {
                Intent.CATEGORY_LEANBACK_LAUNCHER,
                Intent.CATEGORY_LAUNCHER
        };
        for (String cat : categories) {
            Intent q = new Intent(Intent.ACTION_MAIN, null);
            q.addCategory(cat);
            List<ResolveInfo> list = pm.queryIntentActivities(q, 0);
            if (list == null) continue;
            for (ResolveInfo ri : list) {
                if (ri.activityInfo == null) continue;
                String pkg = ri.activityInfo.packageName;
                if (pkg == null || pkg.equals(selfPkg)) continue;
                if (!merged.containsKey(pkg)) {
                    merged.put(pkg, ri);
                }
            }
        }

        final Map<String, Integer> rank = new HashMap<String, Integer>();
        for (int i = 0; i < PINNED_ORDER.size(); i++) {
            rank.put(PINNED_ORDER.get(i), i);
        }

        List<AppEntry> apps = new ArrayList<AppEntry>();
        for (Map.Entry<String, ResolveInfo> entry : merged.entrySet()) {
            String pkg = entry.getKey();
            ResolveInfo ri = entry.getValue();
            CharSequence lbl = ri.loadLabel(pm);
            String label = lbl != null ? lbl.toString().trim() : pkg;
            Drawable icon = null;
            try {
                icon = ri.loadIcon(pm);
            } catch (Exception ignored) {
            }
            boolean isSys = false;
            try {
                ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
                isSys = (ai.flags & ApplicationInfo.FLAG_SYSTEM) != 0;
            } catch (Exception ignored) {
            }
            apps.add(new AppEntry(pkg, label, icon, isSys));
        }

        // Ensure explicitly pinned apps (e.g. preinstalled video apps that omit standard categories)
        // are still discovered via PackageManager if installed on the device.
        for (String pkg : PINNED_ORDER) {
            if (merged.containsKey(pkg)) continue;
            try {
                ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
                Intent launch = null;
                try {
                    launch = pm.getLeanbackLaunchIntentForPackage(pkg);
                } catch (Throwable ignored) {
                }
                if (launch == null) {
                    launch = pm.getLaunchIntentForPackage(pkg);
                }
                if (launch == null) continue;
                CharSequence lbl = pm.getApplicationLabel(ai);
                String label = lbl != null ? lbl.toString().trim() : pkg;
                Drawable icon = null;
                try {
                    icon = pm.getApplicationIcon(ai);
                } catch (Exception ignored) {
                }
                boolean isSys = (ai.flags & ApplicationInfo.FLAG_SYSTEM) != 0;
                apps.add(new AppEntry(pkg, label, icon, isSys));
            } catch (Exception ignored) {
            }
        }

        Collections.sort(apps, new Comparator<AppEntry>() {
            @Override
            public int compare(AppEntry a, AppEntry b) {
                boolean aJelly = PKG_JELLYFIN.equals(a.packageName);
                boolean bJelly = PKG_JELLYFIN.equals(b.packageName);
                if (aJelly != bJelly) return aJelly ? 1 : -1;
                Integer ra = rank.get(a.packageName);
                Integer rb = rank.get(b.packageName);
                if (ra != null && rb != null) return ra.compareTo(rb);
                if (ra != null) return -1;
                if (rb != null) return 1;
                if (a.isSystem != b.isSystem) return a.isSystem ? 1 : -1;
                return a.label.compareToIgnoreCase(b.label);
            }
        });
        return apps;
    }

    public static List<AppEntry> pickTopRowApps(List<AppEntry> allApps, int maxCount) {
        List<AppEntry> out = new ArrayList<AppEntry>();
        AppEntry jellyfin = null;
        for (AppEntry app : allApps) {
            if (PKG_JELLYFIN.equals(app.packageName)) {
                jellyfin = app;
                continue;
            }
            if (!app.isSystem || PINNED_ORDER.contains(app.packageName)) {
                out.add(app);
            }
        }
        int limit = jellyfin != null ? Math.max(0, maxCount - 1) : maxCount;
        if (out.size() > limit) {
            out = new ArrayList<AppEntry>(out.subList(0, limit));
        }
        if (jellyfin != null) {
            out.add(jellyfin);
        }
        return out;
    }

    public static boolean launchApp(Context ctx, String packageName) {
        PackageManager pm = ctx.getPackageManager();
        Intent intent = null;
        try {
            intent = pm.getLeanbackLaunchIntentForPackage(packageName);
        } catch (Throwable ignored) {
        }
        if (intent == null) {
            intent = pm.getLaunchIntentForPackage(packageName);
        }
        if (intent == null) {
            return false;
        }
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            ctx.startActivity(intent);
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    public static boolean launchComponent(Context ctx, String flatComponent) {
        if (flatComponent == null || !flatComponent.contains("/")) return false;
        ComponentName cn = ComponentName.unflattenFromString(flatComponent);
        if (cn == null) return false;
        Intent intent = new Intent();
        intent.setComponent(cn);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            ctx.startActivity(intent);
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    /**
     * Launch XGIMI projection / focus / keystone settings:
     * 1. User-pinned component (discovered via the built-in probe dialog)
     * 2. Known XGIMI settings packages
     * 3. Standard Android Settings fallback
     */
    public static boolean launchProjectionSettings(Context ctx) {
        String pinned = Prefs.getPinnedFocusComponent(ctx);
        if (pinned != null && !pinned.isEmpty() && launchComponent(ctx, pinned)) {
            return true;
        }
        for (String pkg : XGIMI_SETTINGS_PACKAGES) {
            if (launchApp(ctx, pkg)) {
                return true;
            }
        }
        // Try exported main/projection activities inside known XGIMI packages
        List<ActivityCandidate> cands = discoverProjectionActivities(ctx);
        for (ActivityCandidate c : cands) {
            String low = (c.packageName + "." + c.className).toLowerCase(Locale.US);
            if (low.contains("keystone") || low.contains("focus") || low.contains("projection")
                    || low.contains("setting")) {
                if (launchComponent(ctx, c.flatName())) {
                    return true;
                }
            }
        }
        try {
            Intent fallback = new Intent(Settings.ACTION_SETTINGS);
            fallback.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            ctx.startActivity(fallback);
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    /**
     * Scans installed packages on the projector for exported activities related to XGIMI
     * settings, focus, keystone, and projection so the user can test and pin the exact one.
     */
    public static List<ActivityCandidate> discoverProjectionActivities(Context ctx) {
        PackageManager pm = ctx.getPackageManager();
        List<ActivityCandidate> out = new ArrayList<ActivityCandidate>();
        List<PackageInfo> pkgs;
        try {
            pkgs = pm.getInstalledPackages(PackageManager.GET_ACTIVITIES);
        } catch (Exception e) {
            return out;
        }
        if (pkgs == null) return out;

        for (PackageInfo pi : pkgs) {
            String pkg = pi.packageName;
            if (pkg == null) continue;
            String lowPkg = pkg.toLowerCase(Locale.US);
            boolean pkgMatch = lowPkg.contains("xgimi")
                    || lowPkg.contains("setting")
                    || lowPkg.contains("keystone")
                    || lowPkg.contains("focus")
                    || lowPkg.contains("projector")
                    || lowPkg.contains("display");
            if (!pkgMatch || pi.activities == null) continue;

            for (ActivityInfo ai : pi.activities) {
                if (ai == null || !ai.exported) continue;
                String cls = ai.name;
                if (cls == null) continue;
                String lowCls = cls.toLowerCase(Locale.US);
                boolean interesting = lowPkg.contains("setting")
                        || lowPkg.contains("keystone")
                        || lowPkg.contains("focus")
                        || lowPkg.contains("projector")
                        || lowCls.contains("keystone")
                        || lowCls.contains("focus")
                        || lowCls.contains("project")
                        || lowCls.contains("setting")
                        || lowCls.contains("image")
                        || lowCls.contains("display")
                        || lowCls.contains("main");
                if (!interesting) continue;
                CharSequence lbl = ai.loadLabel(pm);
                String label = lbl != null ? lbl.toString().trim() : "";
                out.add(new ActivityCandidate(pkg, cls, label));
            }
        }

        Collections.sort(out, new Comparator<ActivityCandidate>() {
            @Override
            public int compare(ActivityCandidate a, ActivityCandidate b) {
                int sa = scoreCandidate(a);
                int sb = scoreCandidate(b);
                if (sa != sb) return Integer.compare(sb, sa);
                return a.flatName().compareToIgnoreCase(b.flatName());
            }
        });
        return out;
    }

    private static int scoreCandidate(ActivityCandidate c) {
        String s = (c.packageName + "." + c.className).toLowerCase(Locale.US);
        int score = 0;
        if (s.contains("keystone") || s.contains("autokst")) score += 60;
        if (s.contains("focus")) score += 55;
        if (s.contains("project")) score += 45;
        if (s.contains("xgimi.setting") || s.contains("newsettings")) score += 40;
        if (s.contains("xgimi")) score += 20;
        if (s.contains("main")) score += 5;
        return score;
    }
}
