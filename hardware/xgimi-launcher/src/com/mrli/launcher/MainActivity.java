package com.mrli.launcher;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.DialogInterface;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.Drawable;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.text.TextUtils;
import android.util.LruCache;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.text.SimpleDateFormat;
import java.util.ArrayList;
import java.util.Date;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

public class MainActivity extends Activity {
    private static final long POLL_INTERVAL_MS = 60_000L;
    private static final int TOP_ROW_MAX_APPS = 6;
    private static final int ROW1_COLUMNS = 8; // 6 frequent apps + All Apps + Settings
    private static final int CINEMA_COLUMNS = 7; // Up to 6 posters + Full Library entry

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final ExecutorService ioPool = Executors.newFixedThreadPool(3);
    private LruCache<String, Bitmap> posterMemCache;

    private ImageView wallpaperView;
    private View wallpaperScrimView;
    private TextView clockView;
    private TextView dateWeatherView;
    private LinearLayout envStrip;
    private TextView statusPill;
    private LinearLayout appsRow;
    private LinearLayout appsDrawerPanel;
    private LinearLayout settingsDrawerPanel;
    private View allAppsButtonRef;
    private View settingsButtonRef;
    private LinearLayout haRow;
    private TextView haHeaderMeta;
    private LinearLayout cinemaRow;
    private TextView cinemaHeaderMeta;

    private List<XgimiHelper.AppEntry> allApps = new ArrayList<XgimiHelper.AppEntry>();
    private HomeState currentState = null;
    private String lastHaRenderKey = "";
    private String lastCinemaRenderKey = "";
    private boolean usingTvEndpoint = true;
    private boolean isForeground = false;
    private boolean firstFocusDone = false;
    private boolean appsOrderDirty = false;
    private boolean appsDrawerOpen = false;
    private boolean settingsDrawerOpen = false;

    private final SimpleDateFormat clockFmt = new SimpleDateFormat("HH:mm", Locale.getDefault());
    private final SimpleDateFormat fallbackDateFmt = new SimpleDateFormat("M月d日 EEEE", Locale.CHINA);

    private final Runnable clockTicker = new Runnable() {
        @Override
        public void run() {
            updateClock();
            if (isForeground) {
                mainHandler.postDelayed(this, 10_000L);
            }
        }
    };

    private final Runnable pollTicker = new Runnable() {
        @Override
        public void run() {
            refreshRemote(false);
            if (isForeground) {
                mainHandler.postDelayed(this, POLL_INTERVAL_MS);
            }
        }
    };

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        int cacheKb = 4 * 1024; // 4 MB RGB_565 poster memory cap for 2GB RAM projector
        posterMemCache = new LruCache<String, Bitmap>(cacheKb) {
            @Override
            protected int sizeOf(String key, Bitmap value) {
                return Math.max(1, value.getByteCount() / 1024);
            }
        };

        setContentView(buildRootView());
        updateClock();

        // 1. Load local apps asynchronously (sorted by usage count, zero UI jank)
        reloadAppsRow();

        // 2. Load Bing wallpaper (instant disk cache -> background 6h refresh from www.cyeam.com/bing)
        loadWallpaper(false);

        // 3. Sync server-side wake auto-launch registration with mr-li
        syncAutoLaunchAsync(Prefs.isAutoStartEnabled(this));

        // 4. Render cached HomeState immediately for instant <200ms startup
        String cachedJson = Prefs.getCachedHomeJson(this);
        if (cachedJson != null && !cachedJson.isEmpty()) {
            try {
                currentState = HomeState.parse(cachedJson, false);
                renderRemoteState(currentState);
            } catch (Exception ignored) {
            }
        } else {
            renderEmptyRemotePlaceholders();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        isForeground = true;
        if (appsOrderDirty) {
            appsOrderDirty = false;
            reloadAppsRow();
        }
        mainHandler.removeCallbacks(clockTicker);
        mainHandler.removeCallbacks(pollTicker);
        mainHandler.post(clockTicker);
        mainHandler.post(pollTicker);
    }

    @Override
    protected void onPause() {
        super.onPause();
        isForeground = false;
        mainHandler.removeCallbacks(clockTicker);
        mainHandler.removeCallbacks(pollTicker);
    }

    @Override
    protected void onDestroy() {
        super.onDestroy();
        mainHandler.removeCallbacksAndMessages(null);
        ioPool.shutdownNow();
    }

    @Override
    public void onBackPressed() {
        if (appsDrawerOpen) {
            setAppsDrawerOpen(false);
            if (allAppsButtonRef != null) allAppsButtonRef.requestFocus();
            return;
        }
        if (settingsDrawerOpen) {
            setSettingsDrawerOpen(false);
            if (settingsButtonRef != null) settingsButtonRef.requestFocus();
        }
    }

    private View buildRootView() {
        FrameLayout frame = new FrameLayout(this);
        frame.setBackgroundColor(UiKit.COLOR_BG);

        // Layer 0: Full-bleed Bing daily wallpaper (www.cyeam.com/bing)
        wallpaperView = new ImageView(this);
        wallpaperView.setScaleType(ImageView.ScaleType.CENTER_CROP);
        wallpaperView.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        frame.addView(wallpaperView);

        // Layer 1: Adaptive 3-stop cinema scrim (auto-darkens for bright snow/sky wallpapers)
        wallpaperScrimView = new View(this);
        wallpaperScrimView.setBackground(UiKit.adaptiveWallpaperScrim(0.45f));
        wallpaperScrimView.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        frame.addView(wallpaperScrimView);

        // Layer 2: Translucent glass UI foreground
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(Color.TRANSPARENT);
        root.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        int padH = UiKit.dp(this, 28);
        int padTop = UiKit.dp(this, 18);
        int padBottom = UiKit.dp(this, 14);
        root.setPadding(padH, padTop, padH, padBottom);

        // --- Top Bar (non-focusable status strip) ---
        LinearLayout topBar = new LinearLayout(this);
        topBar.setOrientation(LinearLayout.HORIZONTAL);
        topBar.setGravity(Gravity.CENTER_VERTICAL);
        LinearLayout.LayoutParams topLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        topLp.bottomMargin = UiKit.dp(this, 10);
        topBar.setLayoutParams(topLp);

        LinearLayout leftInfo = new LinearLayout(this);
        leftInfo.setOrientation(LinearLayout.HORIZONTAL);
        leftInfo.setGravity(Gravity.CENTER_VERTICAL);
        leftInfo.setLayoutParams(new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        clockView = new TextView(this);
        clockView.setTextColor(UiKit.COLOR_TEXT);
        clockView.setTextSize(32);
        clockView.setTypeface(Typeface.DEFAULT_BOLD);
        UiKit.applyTextShadow(clockView);
        leftInfo.addView(clockView);

        dateWeatherView = new TextView(this);
        dateWeatherView.setTextColor(UiKit.COLOR_SUBTEXT);
        dateWeatherView.setTextSize(16);
        UiKit.applyTextShadow(dateWeatherView);
        LinearLayout.LayoutParams dwLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        dwLp.leftMargin = UiKit.dp(this, 16);
        dateWeatherView.setLayoutParams(dwLp);
        leftInfo.addView(dateWeatherView);
        topBar.addView(leftInfo);

        envStrip = new LinearLayout(this);
        envStrip.setOrientation(LinearLayout.HORIZONTAL);
        envStrip.setGravity(Gravity.CENTER_VERTICAL);
        topBar.addView(envStrip);

        statusPill = makePill("连接中", UiKit.COLOR_SUBTEXT);
        LinearLayout.LayoutParams spLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        spLp.leftMargin = UiKit.dp(this, 8);
        statusPill.setLayoutParams(spLp);
        topBar.addView(statusPill);

        root.addView(topBar);

        // --- Scrollable full-width main area ---
        ScrollView sv = new ScrollView(this);
        sv.setVerticalScrollBarEnabled(false);
        sv.setFillViewport(true);
        sv.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));

        LinearLayout body = new LinearLayout(this);
        body.setOrientation(LinearLayout.VERTICAL);
        sv.addView(body);

        // Row 1: Full-width responsive bar (6 frequent apps + All Apps + Settings)
        body.addView(makeSectionHeader("常用应用", "按使用次数排序", null));
        appsRow = new LinearLayout(this);
        appsRow.setOrientation(LinearLayout.HORIZONTAL);
        appsRow.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        appsRow.setPadding(0, UiKit.dp(this, 8), 0, UiKit.dp(this, 8));
        body.addView(appsRow);

        // Expandable Drawer A: All Apps Grid + Stock Home button
        appsDrawerPanel = makeDrawerContainer();
        body.addView(appsDrawerPanel);

        // Expandable Drawer B: Settings & Home Takeover
        settingsDrawerPanel = makeDrawerContainer();
        body.addView(settingsDrawerPanel);

        // Row 2: Full-width Home Assistant quick controls
        haHeaderMeta = new TextView(this);
        body.addView(makeSectionHeader("智能家居", "按确定键直接控制", haHeaderMeta));
        haRow = new LinearLayout(this);
        haRow.setOrientation(LinearLayout.HORIZONTAL);
        haRow.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        haRow.setPadding(0, UiKit.dp(this, 8), 0, UiKit.dp(this, 8));
        body.addView(haRow);

        // Row 3: Full-width Jellyfin ingested library
        cinemaHeaderMeta = new TextView(this);
        body.addView(makeSectionHeader("家庭影院 · 已入库", "", cinemaHeaderMeta));
        cinemaRow = new LinearLayout(this);
        cinemaRow.setOrientation(LinearLayout.HORIZONTAL);
        cinemaRow.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        cinemaRow.setPadding(0, UiKit.dp(this, 8), 0, UiKit.dp(this, 14));
        body.addView(cinemaRow);

        root.addView(sv);
        frame.addView(root);
        return frame;
    }

    private void loadWallpaper(final boolean forceRefresh) {
        final int targetW = Math.min(1280, Math.max(640, getResources().getDisplayMetrics().widthPixels));
        final int targetH = Math.min(720, Math.max(360, getResources().getDisplayMetrics().heightPixels));
        final String baseUrl = Prefs.getServerUrl(this);
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                if (!forceRefresh) {
                    final MrLiApi.WallpaperResult cached = MrLiApi.loadCachedWallpaper(getCacheDir(), targetW, targetH);
                    if (cached != null) {
                        mainHandler.post(new Runnable() {
                            @Override
                            public void run() {
                                applyWallpaper(cached);
                            }
                        });
                    }
                    if (!MrLiApi.isWallpaperStale(getCacheDir())) {
                        return;
                    }
                }
                final MrLiApi.WallpaperResult fresh = MrLiApi.fetchWallpaper(baseUrl, getCacheDir(), targetW, targetH);
                if (fresh != null) {
                    mainHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            applyWallpaper(fresh);
                        }
                    });
                }
            }
        });
    }

    private void applyWallpaper(MrLiApi.WallpaperResult res) {
        if (wallpaperView != null && res != null && res.bitmap != null) {
            wallpaperView.setImageBitmap(res.bitmap);
            if (wallpaperScrimView != null) {
                wallpaperScrimView.setBackground(UiKit.adaptiveWallpaperScrim(res.luminance));
            }
        }
    }

    private LinearLayout makeDrawerContainer() {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setVisibility(View.GONE);
        box.setBackground(UiKit.roundRect(
                UiKit.COLOR_DRAWER, UiKit.COLOR_BORDER, UiKit.dp(this, 1), UiKit.dp(this, 14)));
        int pad = UiKit.dp(this, 14);
        box.setPadding(pad, UiKit.dp(this, 12), pad, UiKit.dp(this, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.topMargin = UiKit.dp(this, 4);
        lp.bottomMargin = UiKit.dp(this, 10);
        box.setLayoutParams(lp);
        return box;
    }

    private View makeSectionHeader(String title, String defaultSub, TextView metaTarget) {
        LinearLayout bar = new LinearLayout(this);
        bar.setOrientation(LinearLayout.HORIZONTAL);
        bar.setGravity(Gravity.CENTER_VERTICAL);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.topMargin = UiKit.dp(this, 8);
        bar.setLayoutParams(lp);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(17);
        tvTitle.setTypeface(Typeface.DEFAULT_BOLD);
        UiKit.applyTextShadow(tvTitle);
        bar.addView(tvTitle);

        TextView sub = metaTarget != null ? metaTarget : new TextView(this);
        sub.setText(defaultSub);
        sub.setTextColor(UiKit.COLOR_SUBTEXT);
        sub.setTextSize(13);
        UiKit.applyTextShadow(sub);
        LinearLayout.LayoutParams subLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        subLp.leftMargin = UiKit.dp(this, 12);
        sub.setLayoutParams(subLp);
        bar.addView(sub);

        return bar;
    }

    private TextView makePill(String text, int textColor) {
        TextView tv = new TextView(this);
        tv.setText(text);
        tv.setTextColor(textColor);
        tv.setTextSize(13);
        tv.setBackground(UiKit.roundRect(
                UiKit.COLOR_PILL, UiKit.COLOR_BORDER, UiKit.dp(this, 1), UiKit.dp(this, 14)));
        tv.setPadding(UiKit.dp(this, 12), UiKit.dp(this, 6), UiKit.dp(this, 12), UiKit.dp(this, 6));
        return tv;
    }

    private void updateClock() {
        Date now = new Date();
        clockView.setText(clockFmt.format(now));
        if (currentState == null || currentState.dateMain.isEmpty()) {
            dateWeatherView.setText(fallbackDateFmt.format(now));
        }
    }

    private void reloadAppsRow() {
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                final List<XgimiHelper.AppEntry> loaded = XgimiHelper.loadAllLaunchableApps(MainActivity.this);
                final List<XgimiHelper.AppEntry> topApps = XgimiHelper.pickTopRowApps(loaded, TOP_ROW_MAX_APPS);
                mainHandler.post(new Runnable() {
                    @Override
                    public void run() {
                        allApps = loaded;
                        bindAppsRow(topApps);
                        if (appsDrawerOpen) {
                            populateAppsDrawer();
                        }
                    }
                });
            }
        });
    }

    private void bindAppsRow(List<XgimiHelper.AppEntry> topApps) {
        appsRow.removeAllViews();

        View firstCard = null;
        int gap = UiKit.dp(this, 12);
        for (int i = 0; i < topApps.size(); i++) {
            final XgimiHelper.AppEntry app = topApps.get(i);
            View card = makeWeightedAppCard(app.label, app.icon, null, false, gap, new View.OnClickListener() {
                @Override
                public void onClick(View v) {
                    launchTrackedApp(app);
                }
            });
            if (firstCard == null) firstCard = card;
            appsRow.addView(card);
        }

        // Fixed right-end controls on Row 1: All Apps + Settings (fills 100% width cleanly)
        allAppsButtonRef = makeWeightedAppCard(
                appsDrawerOpen ? "收起全部" : "全部应用",
                null,
                appsDrawerOpen ? "▲" : "☰",
                appsDrawerOpen,
                gap,
                new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        setAppsDrawerOpen(!appsDrawerOpen);
                    }
                }
        );
        appsRow.addView(allAppsButtonRef);

        settingsButtonRef = makeWeightedAppCard(
                settingsDrawerOpen ? "收起设置" : "设置",
                null,
                settingsDrawerOpen ? "▲" : "⚙",
                settingsDrawerOpen,
                0,
                new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        setSettingsDrawerOpen(!settingsDrawerOpen);
                    }
                }
        );
        appsRow.addView(settingsButtonRef);

        if (!firstFocusDone && firstCard != null) {
            firstFocusDone = true;
            final View target = firstCard;
            mainHandler.post(new Runnable() {
                @Override
                public void run() {
                    target.requestFocus();
                }
            });
        }
    }

    private void launchTrackedApp(XgimiHelper.AppEntry app) {
        if (XgimiHelper.launchApp(this, app.packageName)) {
            Prefs.recordAppLaunch(this, app.packageName);
            appsOrderDirty = true;
        } else {
            toast("无法启动 " + app.label);
        }
    }

    private void setAppsDrawerOpen(boolean open) {
        if (open && settingsDrawerOpen) {
            settingsDrawerOpen = false;
            settingsDrawerPanel.setVisibility(View.GONE);
        }
        appsDrawerOpen = open;
        updateRow1DrawerTriggers();
        if (open) {
            View first = populateAppsDrawer();
            appsDrawerPanel.setVisibility(View.VISIBLE);
            if (first != null) {
                final View focusTarget = first;
                mainHandler.post(new Runnable() {
                    @Override
                    public void run() {
                        focusTarget.requestFocus();
                    }
                });
            }
        } else {
            appsDrawerPanel.setVisibility(View.GONE);
        }
    }

    private void setSettingsDrawerOpen(boolean open) {
        if (open && appsDrawerOpen) {
            appsDrawerOpen = false;
            appsDrawerPanel.setVisibility(View.GONE);
        }
        settingsDrawerOpen = open;
        updateRow1DrawerTriggers();
        if (open) {
            View first = populateSettingsDrawer();
            settingsDrawerPanel.setVisibility(View.VISIBLE);
            if (first != null) {
                final View focusTarget = first;
                mainHandler.post(new Runnable() {
                    @Override
                    public void run() {
                        focusTarget.requestFocus();
                    }
                });
            }
        } else {
            settingsDrawerPanel.setVisibility(View.GONE);
        }
    }

    private void updateRow1DrawerTriggers() {
        updateTriggerCard(allAppsButtonRef, appsDrawerOpen ? "收起全部" : "全部应用", appsDrawerOpen ? "▲" : "☰", appsDrawerOpen);
        updateTriggerCard(settingsButtonRef, settingsDrawerOpen ? "收起设置" : "设置", settingsDrawerOpen ? "▲" : "⚙", settingsDrawerOpen);
    }

    private void updateTriggerCard(View card, String label, String glyph, boolean expanded) {
        if (!(card instanceof LinearLayout)) return;
        LinearLayout ll = (LinearLayout) card;
        ll.setBackground(UiKit.focusCardDrawable(
                this,
                expanded ? UiKit.COLOR_CARD_CINEMA : UiKit.COLOR_CARD,
                expanded ? UiKit.COLOR_CARD_CINEMA_FOCUSED : UiKit.COLOR_CARD_FOCUSED,
                expanded ? UiKit.COLOR_BORDER_CINEMA : UiKit.COLOR_BORDER,
                12
        ));
        if (ll.getChildCount() >= 2) {
            if (ll.getChildAt(0) instanceof TextView) {
                ((TextView) ll.getChildAt(0)).setText(glyph);
            }
            if (ll.getChildAt(1) instanceof TextView) {
                ((TextView) ll.getChildAt(1)).setText(label);
            }
        }
    }

    private View populateAppsDrawer() {
        appsDrawerPanel.removeAllViews();

        TextView header = new TextView(this);
        header.setText("全部应用（共 " + allApps.size() + " 个 · 末尾可返回极米原桌面 · 按返回键收起）");
        header.setTextColor(UiKit.COLOR_SUBTEXT);
        header.setTextSize(12);
        LinearLayout.LayoutParams hLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        hLp.bottomMargin = UiKit.dp(this, 10);
        header.setLayoutParams(hLp);
        appsDrawerPanel.addView(header);

        Map<String, Integer> counts = Prefs.getAppLaunchCounts(this);
        int totalTiles = allApps.size() + 1; // +1 for "极米原桌面" escape hatch
        int gap = UiKit.dp(this, 10);
        View firstItem = null;
        LinearLayout currentRow = null;

        for (int i = 0; i < totalTiles; i++) {
            int col = i % ROW1_COLUMNS;
            if (col == 0) {
                currentRow = new LinearLayout(this);
                currentRow.setOrientation(LinearLayout.HORIZONTAL);
                LinearLayout.LayoutParams rLp = new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
                if (i > 0) rLp.topMargin = UiKit.dp(this, 10);
                currentRow.setLayoutParams(rLp);
                appsDrawerPanel.addView(currentRow);
            }
            int rightMargin = (col == ROW1_COLUMNS - 1) ? 0 : gap;
            View card;
            if (i < allApps.size()) {
                final XgimiHelper.AppEntry app = allApps.get(i);
                int cnt = counts.containsKey(app.packageName) ? counts.get(app.packageName) : 0;
                String displayName = cnt > 0 ? app.label + " (" + cnt + ")" : app.label;
                card = makeWeightedAppCard(displayName, app.icon, null, false, rightMargin, new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        launchTrackedApp(app);
                    }
                });
            } else {
                // Dedicated escape-hatch button back to stock XGIMI launcher
                card = makeWeightedAppCard("极米原桌面", null, "⌂", true, rightMargin, new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        if (!XgimiHelper.launchStockHome(MainActivity.this)) {
                            toast("未找到极米原厂桌面");
                        }
                    }
                });
            }
            if (firstItem == null) firstItem = card;
            currentRow.addView(card);
        }

        // Pad last row with invisible spacers so cards keep consistent width
        int rem = totalTiles % ROW1_COLUMNS;
        if (rem != 0 && currentRow != null) {
            for (int c = rem; c < ROW1_COLUMNS; c++) {
                View spacer = new View(this);
                LinearLayout.LayoutParams spLp = new LinearLayout.LayoutParams(0, 1, 1f);
                spLp.rightMargin = (c == ROW1_COLUMNS - 1) ? 0 : gap;
                spacer.setLayoutParams(spLp);
                currentRow.addView(spacer);
            }
        }
        return firstItem;
    }

    private View populateSettingsDrawer() {
        settingsDrawerPanel.removeAllViews();

        TextView header = new TextView(this);
        header.setText("系统与桌面设置（按返回键收起）");
        header.setTextColor(UiKit.COLOR_SUBTEXT);
        header.setTextSize(12);
        LinearLayout.LayoutParams hLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        hLp.bottomMargin = UiKit.dp(this, 10);
        header.setLayoutParams(hLp);
        settingsDrawerPanel.addView(header);

        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        settingsDrawerPanel.addView(row);

        int gap = UiKit.dp(this, 12);
        View sysSettingsTile = makeWeightedSettingsTile("⚙ 极米系统设置", "Wi-Fi / 蓝牙 / 画面", gap, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (!XgimiHelper.openSystemSettings(MainActivity.this)) {
                    toast("已尝试呼出极米系统设置（也可按遥控器齿轮键）");
                }
            }
        });
        row.addView(sysSettingsTile);

        boolean autoStart = Prefs.isAutoStartEnabled(this);
        row.addView(makeWeightedSettingsTile(
                autoStart ? "🚀 开机自启：开" : "🚀 开机自启：关",
                autoStart ? "开机/唤醒自动进入本桌面" : "点击开启开机自动进入",
                gap,
                new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        boolean next = !Prefs.isAutoStartEnabled(MainActivity.this);
                        Prefs.setAutoStartEnabled(MainActivity.this, next);
                        syncAutoLaunchAsync(next);
                        populateSettingsDrawer();
                        toast(next ? "已开启：开机或唤醒后自动进入 Mr.Li 影院" : "已关闭开机自动进入");
                    }
                }
        ));

        row.addView(makeWeightedSettingsTile("🔄 立即刷新", "刷新壁纸 / HA / 影院", gap, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                toast("正在刷新...");
                loadWallpaper(true);
                refreshRemote(true);
            }
        }));

        row.addView(makeWeightedSettingsTile("🌐 服务端地址", Prefs.getServerUrl(this), gap, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                showEditServerUrlDialog();
            }
        }));

        row.addView(makeWeightedSettingsTile("📊 重置排序", "清空常用应用统计", 0, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                Prefs.clearAppLaunchCounts(MainActivity.this);
                reloadAppsRow();
                toast("已重置常用应用排序");
            }
        }));

        return sysSettingsTile;
    }

    private View makeWeightedSettingsTile(String title, String sub, int rightMarginPx, View.OnClickListener onClick) {
        LinearLayout tile = new LinearLayout(this);
        tile.setOrientation(LinearLayout.VERTICAL);
        tile.setGravity(Gravity.CENTER_VERTICAL);
        tile.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, UiKit.dp(this, 72), 1f);
        lp.rightMargin = rightMarginPx;
        tile.setLayoutParams(lp);
        tile.setPadding(UiKit.dp(this, 14), UiKit.dp(this, 10), UiKit.dp(this, 14), UiKit.dp(this, 10));
        UiKit.attachFocusScale(tile, 1.0f);
        tile.setOnClickListener(onClick);

        TextView t = new TextView(this);
        t.setText(title);
        t.setTextColor(UiKit.COLOR_TEXT);
        t.setTextSize(14);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        t.setSingleLine(true);
        t.setEllipsize(TextUtils.TruncateAt.END);
        tile.addView(t);

        TextView s = new TextView(this);
        s.setText(sub);
        s.setTextColor(UiKit.COLOR_SUBTEXT);
        s.setTextSize(11);
        s.setSingleLine(true);
        s.setEllipsize(TextUtils.TruncateAt.END);
        LinearLayout.LayoutParams sLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        sLp.topMargin = UiKit.dp(this, 4);
        s.setLayoutParams(sLp);
        tile.addView(s);
        return tile;
    }

    private View makeWeightedAppCard(String label, Drawable icon, String glyph, boolean highlighted,
                                     int rightMarginPx, View.OnClickListener onClick) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setGravity(Gravity.CENTER);
        card.setBackground(UiKit.focusCardDrawable(
                this,
                highlighted ? UiKit.COLOR_CARD_CINEMA : UiKit.COLOR_CARD,
                highlighted ? UiKit.COLOR_CARD_CINEMA_FOCUSED : UiKit.COLOR_CARD_FOCUSED,
                highlighted ? UiKit.COLOR_BORDER_CINEMA : UiKit.COLOR_BORDER,
                12
        ));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, UiKit.dp(this, 106), 1f);
        lp.rightMargin = rightMarginPx;
        card.setLayoutParams(lp);
        card.setPadding(UiKit.dp(this, 8), UiKit.dp(this, 12), UiKit.dp(this, 8), UiKit.dp(this, 10));
        UiKit.attachFocusScale(card, 1.0f);
        card.setOnClickListener(onClick);

        int iconSize = UiKit.dp(this, 48);
        if (icon != null) {
            ImageView iv = new ImageView(this);
            iv.setImageDrawable(icon);
            iv.setScaleType(ImageView.ScaleType.FIT_CENTER);
            iv.setLayoutParams(new LinearLayout.LayoutParams(iconSize, iconSize));
            card.addView(iv);
        } else {
            TextView tvGlyph = new TextView(this);
            tvGlyph.setText(glyph != null ? glyph : "•");
            tvGlyph.setTextColor(UiKit.COLOR_ACCENT);
            tvGlyph.setTextSize(28);
            tvGlyph.setGravity(Gravity.CENTER);
            tvGlyph.setLayoutParams(new LinearLayout.LayoutParams(iconSize, iconSize));
            card.addView(tvGlyph);
        }

        TextView tvName = new TextView(this);
        tvName.setText(label);
        tvName.setTextColor(UiKit.COLOR_TEXT);
        tvName.setTextSize(13);
        tvName.setSingleLine(true);
        tvName.setEllipsize(TextUtils.TruncateAt.END);
        tvName.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams nameLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        nameLp.topMargin = UiKit.dp(this, 8);
        tvName.setLayoutParams(nameLp);
        card.addView(tvName);

        return card;
    }

    private void renderEmptyRemotePlaceholders() {
        haRow.removeAllViews();
        haRow.addView(makeWeightedInfoTile("正在连接 Mr.Li 服务...", Prefs.getServerUrl(this), new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                refreshRemote(true);
            }
        }));
        cinemaRow.removeAllViews();
        cinemaRow.addView(makeCinemaEntryCard("打开 Jellyfin", "打开完整媒体库", 0, true));
    }

    private void refreshRemote(final boolean force) {
        final String baseUrl = Prefs.getServerUrl(this);
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    final MrLiApi.FetchResult res = MrLiApi.fetchHome(baseUrl, force);
                    Prefs.setCachedHomeJson(MainActivity.this, res.rawJson);
                    mainHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            usingTvEndpoint = res.usedTvEndpoint;
                            currentState = res.state;
                            renderRemoteState(res.state);
                        }
                    });
                } catch (final Exception e) {
                    mainHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            statusPill.setText("服务离线");
                            statusPill.setTextColor(UiKit.COLOR_WARN);
                            if (currentState == null) {
                                haRow.removeAllViews();
                                haRow.addView(makeWeightedInfoTile("无法连接 Mr.Li", "点击重试或进设置改地址", new View.OnClickListener() {
                                    @Override
                                    public void onClick(View v) {
                                        refreshRemote(true);
                                    }
                                }));
                            }
                        }
                    });
                }
            }
        });
    }

    private void renderRemoteState(HomeState st) {
        StringBuilder dw = new StringBuilder();
        if (!st.dateMain.isEmpty()) dw.append(st.dateMain);
        if (!st.dateSub.isEmpty()) {
            if (dw.length() > 0) dw.append(" ");
            dw.append(st.dateSub);
        }
        if (!st.weatherText.isEmpty()) {
            if (dw.length() > 0) dw.append(" · ");
            dw.append(st.weatherText);
        }
        if (dw.length() > 0) {
            dateWeatherView.setText(dw.toString());
        }

        envStrip.removeAllViews();
        for (HomeState.EnvRow row : st.envRows) {
            TextView pill = makePill(row.label + " " + row.value, UiKit.COLOR_TEXT);
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            lp.leftMargin = UiKit.dp(this, 8);
            pill.setLayoutParams(lp);
            envStrip.addView(pill);
        }

        statusPill.setText(st.online ? st.haStatusText : "缓存(离线)");
        statusPill.setTextColor(st.online ? UiKit.COLOR_OK : UiKit.COLOR_WARN);

        String focusedTag = null;
        View focused = getCurrentFocus();
        if (focused != null && focused.getTag() instanceof String) {
            focusedTag = (String) focused.getTag();
        }

        String haKey = buildHaRenderKey(st);
        View restoreFocusView = null;
        if (!haKey.equals(lastHaRenderKey)) {
            lastHaRenderKey = haKey;
            haHeaderMeta.setText(st.haConfigured ? st.haStatusText : "预览模式（待配置 HA）");
            haRow.removeAllViews();
            if (st.slots.isEmpty()) {
                haRow.addView(makeWeightedInfoTile("暂无 HA 设备", "点击刷新", new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        refreshRemote(true);
                    }
                }));
            } else {
                int gap = UiKit.dp(this, 12);
                int count = st.slots.size();
                for (int i = 0; i < count; i++) {
                    final HomeState.HaSlot slot = st.slots.get(i);
                    int rm = (i == count - 1) ? 0 : gap;
                    View tile = makeHaTile(slot, rm);
                    String tag = "ha:" + slot.id;
                    tile.setTag(tag);
                    if (tag.equals(focusedTag)) {
                        restoreFocusView = tile;
                    }
                    haRow.addView(tile);
                }
            }
        }

        String cinemaKey = buildCinemaRenderKey(st);
        if (!cinemaKey.equals(lastCinemaRenderKey)) {
            lastCinemaRenderKey = cinemaKey;
            cinemaHeaderMeta.setText(st.cinemaStatusText != null ? st.cinemaStatusText : "");

            cinemaRow.removeAllViews();
            String baseUrl = Prefs.getServerUrl(this);
            int gap = UiKit.dp(this, 12);
            int itemsCount = st.cinemaItems.size();
            boolean hasItems = itemsCount > 0;
            int posterHeightPx = computeResponsivePosterHeightPx();

            for (int i = 0; i < itemsCount; i++) {
                final HomeState.CinemaItem item = st.cinemaItems.get(i);
                View posterCard = makePosterCard(item, baseUrl, posterHeightPx, gap);
                String tag = "movie:" + item.id;
                posterCard.setTag(tag);
                if (tag.equals(focusedTag)) {
                    restoreFocusView = posterCard;
                }
                cinemaRow.addView(posterCard);
            }

            cinemaRow.addView(makeCinemaEntryCard(
                    hasItems ? "进入完整库 →" : "打开 Jellyfin",
                    st.cinemaOnline ? "查看全部影片" : "打开 Jellyfin 客户端",
                    posterHeightPx,
                    !hasItems
            ));

            // Keep poster cards cleanly proportioned even when fewer than 6 items are ingested
            if (hasItems && itemsCount + 1 < CINEMA_COLUMNS) {
                for (int c = itemsCount + 1; c < CINEMA_COLUMNS; c++) {
                    View spacer = new View(this);
                    LinearLayout.LayoutParams spLp = new LinearLayout.LayoutParams(0, 1, 1f);
                    spLp.leftMargin = gap;
                    spacer.setLayoutParams(spLp);
                    cinemaRow.addView(spacer);
                }
            }
        }

        if (restoreFocusView != null) {
            restoreFocusView.requestFocus();
        }
    }

    private int computeResponsivePosterHeightPx() {
        int screenW = getResources().getDisplayMetrics().widthPixels;
        int usableW = screenW - UiKit.dp(this, 56) - UiKit.dp(this, 12) * (CINEMA_COLUMNS - 1);
        int cardW = Math.max(UiKit.dp(this, 110), usableW / CINEMA_COLUMNS);
        return Math.round(cardW * 1.38f);
    }

    private String buildHaRenderKey(HomeState st) {
        StringBuilder sb = new StringBuilder();
        sb.append(st.haConfigured).append('|').append(st.haStatusText).append('|');
        for (HomeState.HaSlot s : st.slots) {
            sb.append(s.id).append(':').append(s.title).append(':')
                    .append(s.statusText).append(':').append(s.active).append(';');
        }
        return sb.toString();
    }

    private String buildCinemaRenderKey(HomeState st) {
        StringBuilder sb = new StringBuilder();
        sb.append(st.cinemaOnline).append('|').append(st.cinemaStatusText).append('|');
        for (HomeState.CinemaItem it : st.cinemaItems) {
            sb.append(it.id).append(':').append(it.title).append(':')
                    .append(it.subtitle).append(':').append(it.progressPercent).append(';');
        }
        return sb.toString();
    }

    private View makeHaTile(final HomeState.HaSlot slot, int rightMarginPx) {
        final boolean isCinemaMode = "cinema_mode".equals(slot.id);
        int normalFill = isCinemaMode
                ? UiKit.COLOR_CARD_CINEMA
                : (slot.active ? UiKit.COLOR_CARD_ACTIVE : UiKit.COLOR_CARD);
        int focusedFill = isCinemaMode
                ? UiKit.COLOR_CARD_CINEMA_FOCUSED
                : (slot.active ? UiKit.COLOR_CARD_ACTIVE_FOCUSED : UiKit.COLOR_CARD_FOCUSED);
        int border = isCinemaMode
                ? UiKit.COLOR_BORDER_CINEMA
                : (slot.active ? UiKit.COLOR_BORDER_ACTIVE : UiKit.COLOR_BORDER);

        LinearLayout tile = new LinearLayout(this);
        tile.setOrientation(LinearLayout.VERTICAL);
        tile.setGravity(Gravity.CENTER_VERTICAL);
        tile.setBackground(UiKit.focusCardDrawable(this, normalFill, focusedFill, border, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, UiKit.dp(this, 74), 1f);
        lp.rightMargin = rightMarginPx;
        tile.setLayoutParams(lp);
        tile.setPadding(UiKit.dp(this, 14), UiKit.dp(this, 10), UiKit.dp(this, 14), UiKit.dp(this, 10));
        UiKit.attachFocusScale(tile, 1.0f);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(slotIconPrefix(slot.id) + slot.title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(15);
        tvTitle.setTypeface(Typeface.DEFAULT_BOLD);
        tvTitle.setSingleLine(true);
        tvTitle.setEllipsize(TextUtils.TruncateAt.END);
        tile.addView(tvTitle);

        final TextView tvStatus = new TextView(this);
        String stText = slot.statusText != null && !slot.statusText.isEmpty()
                ? slot.statusText
                : (slot.momentary ? "按确定执行" : (slot.active ? "已开启" : "已关闭"));
        tvStatus.setText(stText);
        tvStatus.setTextColor(slot.active ? UiKit.COLOR_OK : UiKit.COLOR_SUBTEXT);
        tvStatus.setTextSize(12);
        tvStatus.setSingleLine(true);
        LinearLayout.LayoutParams sLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        sLp.topMargin = UiKit.dp(this, 4);
        tvStatus.setLayoutParams(sLp);
        tile.addView(tvStatus);

        tile.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                tvStatus.setText("执行中...");
                tvStatus.setTextColor(UiKit.COLOR_ACCENT);
                triggerHaAction(slot.id);
            }
        });
        return tile;
    }

    private String slotIconPrefix(String id) {
        if ("cinema_mode".equals(id)) return "🎬 ";
        if ("light".equals(id)) return "💡 ";
        if ("lamp_mode".equals(id)) return "🛋 ";
        if ("curtain_open".equals(id) || "curtain_close".equals(id)) return "🪟 ";
        if ("purifier".equals(id)) return "🍃 ";
        if ("fan".equals(id)) return "🌀 ";
        if ("camera".equals(id)) return "📷 ";
        return "• ";
    }

    private void triggerHaAction(final String slotId) {
        final String baseUrl = Prefs.getServerUrl(this);
        final boolean useTv = usingTvEndpoint;
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    final MrLiApi.ActionResult res = MrLiApi.executeAction(baseUrl, slotId, useTv);
                    if (res.stateJson != null) {
                        Prefs.setCachedHomeJson(MainActivity.this, res.stateJson);
                    }
                    mainHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            toast(res.message);
                            if (res.state != null) {
                                currentState = res.state;
                                renderRemoteState(res.state);
                            }
                        }
                    });
                } catch (final Exception e) {
                    mainHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            toast("控制失败：" + e.getMessage());
                            refreshRemote(false);
                        }
                    });
                }
            }
        });
    }

    private View makeWeightedInfoTile(String title, String sub, View.OnClickListener onClick) {
        LinearLayout tile = new LinearLayout(this);
        tile.setOrientation(LinearLayout.VERTICAL);
        tile.setGravity(Gravity.CENTER_VERTICAL);
        tile.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        tile.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, UiKit.dp(this, 74)));
        tile.setPadding(UiKit.dp(this, 16), UiKit.dp(this, 10), UiKit.dp(this, 16), UiKit.dp(this, 10));
        UiKit.attachFocusScale(tile, 1.0f);
        tile.setOnClickListener(onClick);

        TextView t = new TextView(this);
        t.setText(title);
        t.setTextColor(UiKit.COLOR_TEXT);
        t.setTextSize(15);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        tile.addView(t);

        TextView s = new TextView(this);
        s.setText(sub);
        s.setTextColor(UiKit.COLOR_SUBTEXT);
        s.setTextSize(12);
        s.setSingleLine(true);
        s.setEllipsize(TextUtils.TruncateAt.END);
        tile.addView(s);
        return tile;
    }

    private View makePosterCard(final HomeState.CinemaItem item, final String baseUrl,
                                int posterHeightPx, int rightMarginPx) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        lp.rightMargin = rightMarginPx;
        card.setLayoutParams(lp);
        card.setPadding(UiKit.dp(this, 6), UiKit.dp(this, 6), UiKit.dp(this, 6), UiKit.dp(this, 8));
        UiKit.attachFocusScale(card, 1.0f);

        FrameLayout posterBox = new FrameLayout(this);
        posterBox.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, posterHeightPx));
        posterBox.setBackgroundColor(Color.parseColor("#0F172A"));

        final ImageView iv = new ImageView(this);
        iv.setScaleType(ImageView.ScaleType.CENTER_CROP);
        iv.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        posterBox.addView(iv);

        if (item.progressPercent > 0) {
            View track = new View(this);
            track.setBackgroundColor(Color.argb(180, 15, 23, 42));
            FrameLayout.LayoutParams tLp = new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, UiKit.dp(this, 4));
            tLp.gravity = Gravity.BOTTOM;
            track.setLayoutParams(tLp);
            posterBox.addView(track);

            LinearLayout barRow = new LinearLayout(this);
            barRow.setOrientation(LinearLayout.HORIZONTAL);
            FrameLayout.LayoutParams bLp = new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, UiKit.dp(this, 4));
            bLp.gravity = Gravity.BOTTOM;
            barRow.setLayoutParams(bLp);

            View fill = new View(this);
            fill.setBackgroundColor(UiKit.COLOR_ACCENT);
            fill.setLayoutParams(new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, item.progressPercent));
            barRow.addView(fill);

            View rest = new View(this);
            rest.setLayoutParams(new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, Math.max(1, 100 - item.progressPercent)));
            barRow.addView(rest);
            posterBox.addView(barRow);
        }

        card.addView(posterBox);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(item.title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(13);
        tvTitle.setTypeface(Typeface.DEFAULT_BOLD);
        tvTitle.setSingleLine(true);
        tvTitle.setEllipsize(TextUtils.TruncateAt.END);
        LinearLayout.LayoutParams tLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        tLp.topMargin = UiKit.dp(this, 6);
        tvTitle.setLayoutParams(tLp);
        card.addView(tvTitle);

        TextView tvSub = new TextView(this);
        tvSub.setText(item.subtitle);
        tvSub.setTextColor(UiKit.COLOR_SUBTEXT);
        tvSub.setTextSize(11);
        tvSub.setSingleLine(true);
        tvSub.setEllipsize(TextUtils.TruncateAt.END);
        card.addView(tvSub);

        Bitmap mem = posterMemCache.get(item.id);
        if (mem != null) {
            iv.setImageBitmap(mem);
        } else {
            ioPool.execute(new Runnable() {
                @Override
                public void run() {
                    final Bitmap bmp = MrLiApi.fetchPoster(baseUrl, item.posterUrl, item.id, getCacheDir());
                    if (bmp != null) {
                        posterMemCache.put(item.id, bmp);
                        mainHandler.post(new Runnable() {
                            @Override
                            public void run() {
                                iv.setImageBitmap(bmp);
                            }
                        });
                    }
                }
            });
        }

        card.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                playCinemaItem(item);
            }
        });
        return card;
    }

    private View makeCinemaEntryCard(String title, String sub, int posterHeightPx, boolean fullWidthBanner) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(fullWidthBanner ? LinearLayout.HORIZONTAL : LinearLayout.VERTICAL);
        card.setGravity(Gravity.CENTER);
        card.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        if (fullWidthBanner) {
            card.setLayoutParams(new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, UiKit.dp(this, 92)));
        } else {
            card.setLayoutParams(new LinearLayout.LayoutParams(
                    0, posterHeightPx + UiKit.dp(this, 48), 1f));
        }
        card.setPadding(UiKit.dp(this, 12), UiKit.dp(this, 12), UiKit.dp(this, 12), UiKit.dp(this, 12));
        UiKit.attachFocusScale(card, 1.0f);

        TextView icon = new TextView(this);
        icon.setText("▶");
        icon.setTextColor(UiKit.COLOR_ACCENT);
        icon.setTextSize(28);
        card.addView(icon);

        LinearLayout textCol = new LinearLayout(this);
        textCol.setOrientation(LinearLayout.VERTICAL);
        textCol.setGravity(fullWidthBanner ? Gravity.START : Gravity.CENTER_HORIZONTAL);
        LinearLayout.LayoutParams colLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        if (fullWidthBanner) {
            colLp.leftMargin = UiKit.dp(this, 14);
        } else {
            colLp.topMargin = UiKit.dp(this, 10);
        }
        textCol.setLayoutParams(colLp);

        TextView t = new TextView(this);
        t.setText(title);
        t.setTextColor(UiKit.COLOR_TEXT);
        t.setTextSize(14);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        t.setGravity(Gravity.CENTER);
        textCol.addView(t);

        TextView s = new TextView(this);
        s.setText(sub);
        s.setTextColor(UiKit.COLOR_SUBTEXT);
        s.setTextSize(11);
        s.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams sLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        sLp.topMargin = UiKit.dp(this, 3);
        s.setLayoutParams(sLp);
        textCol.addView(s);

        card.addView(textCol);

        card.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (!XgimiHelper.launchApp(MainActivity.this, XgimiHelper.PKG_JELLYFIN)) {
                    toast("未安装 Jellyfin TV 客户端");
                }
            }
        });
        return card;
    }

    private void playCinemaItem(final HomeState.CinemaItem item) {
        if (!XgimiHelper.launchApp(this, XgimiHelper.PKG_JELLYFIN)) {
            toast("未安装 Jellyfin TV 客户端");
            return;
        }
        toast("正在打开 Jellyfin 播放：" + item.title);
        final String baseUrl = Prefs.getServerUrl(this);
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    MrLiApi.requestPlay(baseUrl, item.id, item.resumeTicks);
                } catch (Exception ignored) {
                }
            }
        });
    }

    private void showEditServerUrlDialog() {
        final EditText input = new EditText(this);
        input.setText(Prefs.getServerUrl(this));
        input.setSingleLine(true);
        new AlertDialog.Builder(this)
                .setTitle("Mr.Li 服务端地址")
                .setMessage("例如：http://192.168.1.12:18081")
                .setView(input)
                .setPositiveButton("保存并刷新", new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface dialog, int which) {
                        Prefs.setServerUrl(MainActivity.this, input.getText().toString());
                        toast("已保存：" + Prefs.getServerUrl(MainActivity.this));
                        if (settingsDrawerOpen) {
                            populateSettingsDrawer();
                        }
                        refreshRemote(true);
                    }
                })
                .setNegativeButton("取消", null)
                .show();
    }

    private void syncAutoLaunchAsync(final boolean enabled) {
        final String baseUrl = Prefs.getServerUrl(this);
        ioPool.execute(new Runnable() {
            @Override
            public void run() {
                MrLiApi.syncAutoLaunch(baseUrl, enabled, MrLiApi.getLocalLanIpv4());
            }
        });
    }

    private void toast(String msg) {
        if (msg == null || msg.isEmpty()) return;
        Toast.makeText(this, msg, Toast.LENGTH_SHORT).show();
    }
}
