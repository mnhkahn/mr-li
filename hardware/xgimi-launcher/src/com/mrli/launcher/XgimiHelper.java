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
import android.os.Build;
import android.provider.Settings;

import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetAddress;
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
            "com.baidu.netdisk.tv",       // 百度网盘
            PKG_JELLYFIN                  // Jellyfin 放最后
    );

    /** Package names hidden from launcher & All-Apps drawer (bloatware / redundant tools). */
    private static final List<String> HIDDEN_PACKAGES = Arrays.asList(
            "com.xgimi.doubanfm",         // 酷狗音乐
            "com.hpplay.happyplay.aw",    // 乐播投屏
            "com.xgimi.wirelessscreen",   // 极米投屏
            "com.xgimi.vcontrol",         // 极米助手
            "com.xgimi.zhushou",          // 极米助手
            "com.xgimi.home",             // 极米原桌面（单独保留在末尾快捷入口）
            "com.xgimi.launcher"
    );

    /** Localized app names hidden from launcher & All-Apps drawer. */
    private static final String[] HIDDEN_LABEL_KEYWORDS = new String[] {
            "酷狗音乐",
            "玩机攻略",
            "任意门",
            "乐播投屏",
            "应用中心",
            "投影管家",
            "极米助手",
            "极米投屏",
            "极米应用"
    };

    /** Exact launcher component captured from the device's own "系统设置" entry before hiding it. */
    private static volatile String discoveredSettingsComponent = null;

    /** Known XGIMI / Android TV Settings packages in priority order. */
    private static final String[] SETTINGS_PACKAGES = new String[] {
            "com.android.newsettings",
            "com.xgimi.newsettings",
            "com.xgimi.setting",
            "com.xgimi.settings",
            "com.android.tv.settings",
            "com.android.settings"
    };

    /** Known explicit Setting activities on XGIMI GMUI / INUI & Android TV. */
    private static final String[][] SETTINGS_COMPONENTS = new String[][] {
            { "com.android.newsettings", "com.android.newsettings.Settings" },
            { "com.android.newsettings", "com.android.newsettings.MainActivity" },
            { "com.android.newsettings", "com.xgimi.newsettings.MainActivity" },
            { "com.android.newsettings", "com.xgimi.newsettings.SettingsActivity" },
            { "com.xgimi.newsettings", "com.xgimi.newsettings.MainActivity" },
            { "com.xgimi.setting", "com.xgimi.setting.MainActivity" },
            { "com.xgimi.setting", "com.xgimi.setting.SettingActivity" },
            { "com.xgimi.settings", "com.xgimi.settings.MainActivity" },
            { "com.android.tv.settings", "com.android.tv.settings.MainSettings" },
            { "com.android.settings", "com.android.settings.Settings" }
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

            if (isSystemSettingsEntry(pkg, label)) {
                if (ri.activityInfo != null && ri.activityInfo.name != null) {
                    discoveredSettingsComponent = pkg + "/" + ri.activityInfo.name;
                }
                continue;
            }
            if (isHiddenApp(pkg, label)) {
                continue;
            }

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
            if (merged.containsKey(pkg) || HIDDEN_PACKAGES.contains(pkg)) continue;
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
                if (isHiddenApp(pkg, label)) continue;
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

        final Map<String, Integer> launchCounts = Prefs.getAppLaunchCounts(ctx);

        Collections.sort(apps, new Comparator<AppEntry>() {
            @Override
            public int compare(AppEntry a, AppEntry b) {
                int ca = launchCounts.containsKey(a.packageName) ? launchCounts.get(a.packageName) : 0;
                int cb = launchCounts.containsKey(b.packageName) ? launchCounts.get(b.packageName) : 0;
                if (ca != cb) return Integer.compare(cb, ca);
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
        for (AppEntry app : allApps) {
            if (out.size() >= maxCount) break;
            if (!app.isSystem || PINNED_ORDER.contains(app.packageName)) {
                out.add(app);
            }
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

    /** Launch the stock XGIMI launcher explicitly when user chooses "极米原桌面". */
    public static boolean launchStockHome(Context ctx) {
        HomeKeyService.allowStockHomeSession();
        String[] stockPkgs = new String[] {
                HomeKeyService.XGIMI_STOCK_HOME,
                HomeKeyService.XGIMI_STOCK_LAUNCHER
        };
        for (String pkg : stockPkgs) {
            if (launchApp(ctx, pkg)) {
                return true;
            }
        }
        // Fallback: query CATEGORY_HOME activities excluding ourselves
        PackageManager pm = ctx.getPackageManager();
        Intent homeIntent = new Intent(Intent.ACTION_MAIN);
        homeIntent.addCategory(Intent.CATEGORY_HOME);
        List<ResolveInfo> homes = pm.queryIntentActivities(homeIntent, 0);
        if (homes != null) {
            String selfPkg = ctx.getPackageName();
            for (ResolveInfo ri : homes) {
                if (ri.activityInfo == null) continue;
                String pkg = ri.activityInfo.packageName;
                if (pkg == null || pkg.equals(selfPkg)) continue;
                if (launchComponent(ctx, pkg + "/" + ri.activityInfo.name)) {
                    return true;
                }
            }
        }
        return false;
    }

    /** Try opening Android Home-app chooser, falling back to Accessibility settings. */
    public static boolean openHomeTakeoverSettings(Context ctx) {
        String[] actions = new String[] {
                Settings.ACTION_HOME_SETTINGS,
                Settings.ACTION_ACCESSIBILITY_SETTINGS
        };
        PackageManager pm = ctx.getPackageManager();
        for (String action : actions) {
            Intent intent = new Intent(action);
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            if (pm.resolveActivity(intent, 0) != null) {
                try {
                    ctx.startActivity(intent);
                    return true;
                } catch (Exception ignored) {
                }
            }
        }
        return false;
    }

    private static boolean isSystemSettingsEntry(String pkg, String label) {
        if ("系统设置".equals(label) || "设置".equals(label) || "Settings".equalsIgnoreCase(label)) {
            return true;
        }
        for (String sp : SETTINGS_PACKAGES) {
            if (sp.equals(pkg)) return true;
        }
        String low = pkg.toLowerCase(Locale.US);
        return low.contains("xgimi") && low.contains("setting");
    }

    private static boolean isHiddenApp(String pkg, String label) {
        if (HIDDEN_PACKAGES.contains(pkg)) {
            return true;
        }
        String lowPkg = pkg.toLowerCase(Locale.US);
        if (lowPkg.startsWith("com.hpplay.") || lowPkg.startsWith("com.kugou.")) {
            return true;
        }
        if (label != null) {
            for (String kw : HIDDEN_LABEL_KEYWORDS) {
                if (label.contains(kw)) {
                    return true;
                }
            }
        }
        return false;
    }

    /**
     * Opens XGIMI / Android TV System Settings with multi-layer fallback:
     * 0. Exact launcher Activity captured from the device's own "系统设置" entry
     * 1. XGIMI SettingService (GMUI/INUI `com.android.newsettings/com.xgimi.newsettings.SettingService`)
     * 2. Explicit known XGIMI / Android TV Settings activities
     * 3. Launch intent or exported Activity of installed settings packages
     * 4. Standard Android ACTION_SETTINGS / ACTION_WIFI_SETTINGS
     * 5. XGIMI local vcontrol UDP Menu/Settings key fallback (127.0.0.1:16735)
     */
    public static boolean openSystemSettings(Context ctx) {
        PackageManager pm = ctx.getPackageManager();

        // 0. Exact component captured from the device's own "系统设置" icon (100% match)
        String captured = discoveredSettingsComponent;
        if (captured != null && !captured.isEmpty() && launchComponent(ctx, captured)) {
            return true;
        }

        // 1. XGIMI GMUI/INUI SettingService (the native settings host on many XGIMI models)
        if (tryStartXgimiSettingService(ctx, pm, "com.android.newsettings", "com.xgimi.newsettings.SettingService")) {
            return true;
        }
        if (tryStartXgimiSettingService(ctx, pm, "com.xgimi.newsettings", "com.xgimi.newsettings.SettingService")) {
            return true;
        }

        // 2. Explicit known XGIMI / Android TV Settings activities
        for (String[] pair : SETTINGS_COMPONENTS) {
            Intent intent = new Intent();
            intent.setComponent(new ComponentName(pair[0], pair[1]));
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            if (pm.resolveActivity(intent, 0) != null) {
                try {
                    ctx.startActivity(intent);
                    return true;
                } catch (Exception ignored) {
                }
            }
        }

        // 3. Package launch intent or first exported activity on known settings packages
        for (String pkg : SETTINGS_PACKAGES) {
            if (launchApp(ctx, pkg)) {
                return true;
            }
            if (tryLaunchFirstExportedActivity(ctx, pm, pkg)) {
                return true;
            }
        }

        // 4. Standard Android settings actions
        String[] actions = new String[] {
                Settings.ACTION_SETTINGS,
                Settings.ACTION_WIFI_SETTINGS,
                Settings.ACTION_DISPLAY_SETTINGS
        };
        for (String action : actions) {
            Intent intent = new Intent(action);
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            if (pm.resolveActivity(intent, 0) != null) {
                try {
                    ctx.startActivity(intent);
                    return true;
                } catch (Exception ignored) {
                }
            }
        }

        // 5. Scan any installed package whose name contains "setting" for an exported activity
        try {
            List<PackageInfo> pkgs = pm.getInstalledPackages(PackageManager.GET_ACTIVITIES);
            if (pkgs != null) {
                for (PackageInfo pi : pkgs) {
                    String pkg = pi.packageName;
                    if (pkg == null) continue;
                    String low = pkg.toLowerCase(Locale.US);
                    if (!low.contains("setting")) continue;
                    if (tryLaunchFirstExportedActivity(ctx, pm, pkg)) {
                        return true;
                    }
                }
            }
        } catch (Exception ignored) {
        }

        // 6. Last-resort: trigger XGIMI vcontrol local menu/settings key over loopback UDP 16735
        sendLoopbackKeyAsync("KEYPRESSES:139");
        return false;
    }

    private static boolean tryStartXgimiSettingService(Context ctx, PackageManager pm, String pkg, String cls) {
        Intent svc = new Intent("com.xgimi.settings.SETTINGS");
        svc.setComponent(new ComponentName(pkg, cls));
        svc.putExtra("data", "Settings://com.xgimi.misckey.main/mainPage");
        svc.putExtra("packageName", "com.xgimi.misckey");
        if (pm.resolveService(svc, 0) == null) {
            return false;
        }
        try {
            ctx.startService(svc);
            return true;
        } catch (IllegalStateException bgRestricted) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                try {
                    ctx.startForegroundService(svc);
                    return true;
                } catch (Exception ignored) {
                }
            }
        } catch (Exception ignored) {
        }
        return false;
    }

    private static boolean tryLaunchFirstExportedActivity(Context ctx, PackageManager pm, String pkg) {
        try {
            PackageInfo pi = pm.getPackageInfo(pkg, PackageManager.GET_ACTIVITIES);
            if (pi == null || pi.activities == null) return false;
            // Prefer Main/Settings activity first
            ActivityInfo fallback = null;
            for (ActivityInfo ai : pi.activities) {
                if (ai == null || !ai.exported || ai.name == null) continue;
                String low = ai.name.toLowerCase(Locale.US);
                if (low.contains("main") || low.contains("setting") || low.contains("home")) {
                    if (launchComponent(ctx, pkg + "/" + ai.name)) {
                        return true;
                    }
                } else if (fallback == null) {
                    fallback = ai;
                }
            }
            if (fallback != null) {
                return launchComponent(ctx, pkg + "/" + fallback.name);
            }
        } catch (Exception ignored) {
        }
        return false;
    }

    private static void sendLoopbackKeyAsync(final String payload) {
        new Thread(new Runnable() {
            @Override
            public void run() {
                DatagramSocket sock = null;
                try {
                    sock = new DatagramSocket();
                    byte[] data = payload.getBytes("UTF-8");
                    InetAddress addr = InetAddress.getByName("127.0.0.1");
                    sock.send(new DatagramPacket(data, data.length, addr, 16735));
                } catch (Exception ignored) {
                } finally {
                    if (sock != null) sock.close();
                }
            }
        }).start();
    }
}
