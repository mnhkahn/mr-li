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
import android.view.KeyEvent;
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
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

public class MainActivity extends Activity {
    private static final long POLL_INTERVAL_MS = 60_000L;
    private static final int TOP_ROW_MAX_APPS = 11;

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final ExecutorService ioPool = Executors.newFixedThreadPool(3);
    private LruCache<String, Bitmap> posterMemCache;

    private TextView clockView;
    private TextView dateWeatherView;
    private LinearLayout envStrip;
    private TextView statusPill;
    private LinearLayout appsRow;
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

        // 1. Load local apps immediately (Row 1 needs zero network!)
        reloadAppsRow();

        // 2. Render cached HomeState immediately for instant <200ms startup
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
        // Stay on home screen when pressing Back at top level
    }

    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_MENU) {
            toast("正在刷新状态...");
            refreshRemote(true);
            return true;
        }
        return super.onKeyDown(keyCode, event);
    }

    private View buildRootView() {
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(UiKit.COLOR_BG);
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
        topLp.bottomMargin = UiKit.dp(this, 12);
        topBar.setLayoutParams(topLp);

        LinearLayout leftInfo = new LinearLayout(this);
        leftInfo.setOrientation(LinearLayout.HORIZONTAL);
        leftInfo.setGravity(Gravity.CENTER_VERTICAL);
        leftInfo.setLayoutParams(new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        clockView = new TextView(this);
        clockView.setTextColor(UiKit.COLOR_TEXT);
        clockView.setTextSize(30);
        clockView.setTypeface(Typeface.DEFAULT_BOLD);
        leftInfo.addView(clockView);

        dateWeatherView = new TextView(this);
        dateWeatherView.setTextColor(UiKit.COLOR_SUBTEXT);
        dateWeatherView.setTextSize(15);
        LinearLayout.LayoutParams dwLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        dwLp.leftMargin = UiKit.dp(this, 14);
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

        // --- Scrollable 3-row main area ---
        ScrollView sv = new ScrollView(this);
        sv.setVerticalScrollBarEnabled(false);
        sv.setFillViewport(true);
        sv.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));

        LinearLayout body = new LinearLayout(this);
        body.setOrientation(LinearLayout.VERTICAL);
        sv.addView(body);

        // Row 1: Frequent Apps + Projection Focus/Settings (default initial focus)
        body.addView(makeSectionHeader("常用应用", "开屏直达 · 遥控器齿轮键与对焦拨片全局可用", null));
        appsRow = new LinearLayout(this);
        appsRow.setOrientation(LinearLayout.HORIZONTAL);
        appsRow.setClipChildren(false);
        appsRow.setClipToPadding(false);
        appsRow.setPadding(UiKit.dp(this, 4), UiKit.dp(this, 8), UiKit.dp(this, 4), UiKit.dp(this, 10));
        body.addView(wrapHorizontal(appsRow));

        // Row 2: Home Assistant quick controls
        haHeaderMeta = new TextView(this);
        body.addView(makeSectionHeader("智能家居", "按确定键直接控制", haHeaderMeta));
        haRow = new LinearLayout(this);
        haRow.setOrientation(LinearLayout.HORIZONTAL);
        haRow.setClipChildren(false);
        haRow.setClipToPadding(false);
        haRow.setPadding(UiKit.dp(this, 4), UiKit.dp(this, 8), UiKit.dp(this, 4), UiKit.dp(this, 10));
        body.addView(wrapHorizontal(haRow));

        // Row 3: Jellyfin family-safe ingested library (NO downloads)
        cinemaHeaderMeta = new TextView(this);
        body.addView(makeSectionHeader("家庭影院 · 已入库", "分级过滤保护中", cinemaHeaderMeta));
        cinemaRow = new LinearLayout(this);
        cinemaRow.setOrientation(LinearLayout.HORIZONTAL);
        cinemaRow.setClipChildren(false);
        cinemaRow.setClipToPadding(false);
        cinemaRow.setPadding(UiKit.dp(this, 4), UiKit.dp(this, 8), UiKit.dp(this, 4), UiKit.dp(this, 14));
        body.addView(wrapHorizontal(cinemaRow));

        root.addView(sv);
        return root;
    }

    private HorizontalScrollView wrapHorizontal(LinearLayout row) {
        HorizontalScrollView hsv = new HorizontalScrollView(this);
        hsv.setHorizontalScrollBarEnabled(false);
        hsv.setClipChildren(false);
        hsv.setClipToPadding(false);
        hsv.setLayoutParams(new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        hsv.addView(row);
        return hsv;
    }

    private View makeSectionHeader(String title, String defaultSub, TextView metaTarget) {
        LinearLayout bar = new LinearLayout(this);
        bar.setOrientation(LinearLayout.HORIZONTAL);
        bar.setGravity(Gravity.CENTER_VERTICAL);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.topMargin = UiKit.dp(this, 6);
        bar.setLayoutParams(lp);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(16);
        tvTitle.setTypeface(Typeface.DEFAULT_BOLD);
        bar.addView(tvTitle);

        TextView sub = metaTarget != null ? metaTarget : new TextView(this);
        sub.setText(defaultSub);
        sub.setTextColor(UiKit.COLOR_SUBTEXT);
        sub.setTextSize(12);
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
        tv.setPadding(UiKit.dp(this, 11), UiKit.dp(this, 5), UiKit.dp(this, 11), UiKit.dp(this, 5));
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
                    }
                });
            }
        });
    }

    private void bindAppsRow(List<XgimiHelper.AppEntry> topApps) {
        appsRow.removeAllViews();

        View firstCard = null;
        for (final XgimiHelper.AppEntry app : topApps) {
            View card = makeAppCard(app.label, app.icon, null, new View.OnClickListener() {
                @Override
                public void onClick(View v) {
                    if (!XgimiHelper.launchApp(MainActivity.this, app.packageName)) {
                        toast("无法启动 " + app.label);
                    }
                }
            });
            if (firstCard == null) firstCard = card;
            appsRow.addView(card);
        }

        // Utility cards at the right end of Row 1: All Apps + Focus/Keystone + Settings
        appsRow.addView(makeAppCard("全部应用", null, "☰", new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                showAllAppsDialog();
            }
        }));

        String focusTitle = Prefs.getPinnedFocusLabel(this);
        if (focusTitle == null || focusTitle.isEmpty()) {
            focusTitle = "对焦/校正";
        }
        appsRow.addView(makeAppCard(focusTitle, null, "◎", new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (!XgimiHelper.launchProjectionSettings(MainActivity.this)) {
                    toast("未找到投影设置入口，请在桌面设置中探测绑定");
                }
            }
        }));

        appsRow.addView(makeAppCard("桌面设置", null, "⚙", new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                showSettingsDialog();
            }
        }));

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

    private View makeAppCard(String label, Drawable icon, String glyph, View.OnClickListener onClick) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setGravity(Gravity.CENTER);
        card.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        int w = UiKit.dp(this, 102);
        int h = UiKit.dp(this, 96);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(w, h);
        lp.rightMargin = UiKit.dp(this, 12);
        card.setLayoutParams(lp);
        card.setPadding(UiKit.dp(this, 8), UiKit.dp(this, 10), UiKit.dp(this, 8), UiKit.dp(this, 8));
        UiKit.attachFocusScale(card, 1.06f);
        card.setOnClickListener(onClick);

        if (icon != null) {
            ImageView iv = new ImageView(this);
            iv.setImageDrawable(icon);
            iv.setScaleType(ImageView.ScaleType.FIT_CENTER);
            int iconSize = UiKit.dp(this, 44);
            iv.setLayoutParams(new LinearLayout.LayoutParams(iconSize, iconSize));
            card.addView(iv);
        } else {
            TextView tvGlyph = new TextView(this);
            tvGlyph.setText(glyph != null ? glyph : "•");
            tvGlyph.setTextColor(UiKit.COLOR_ACCENT);
            tvGlyph.setTextSize(26);
            tvGlyph.setGravity(Gravity.CENTER);
            int iconSize = UiKit.dp(this, 44);
            tvGlyph.setLayoutParams(new LinearLayout.LayoutParams(iconSize, iconSize));
            card.addView(tvGlyph);
        }

        TextView tvName = new TextView(this);
        tvName.setText(label);
        tvName.setTextColor(UiKit.COLOR_TEXT);
        tvName.setTextSize(12);
        tvName.setSingleLine(true);
        tvName.setEllipsize(TextUtils.TruncateAt.END);
        tvName.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams nameLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        nameLp.topMargin = UiKit.dp(this, 6);
        tvName.setLayoutParams(nameLp);
        card.addView(tvName);

        return card;
    }

    private void renderEmptyRemotePlaceholders() {
        haRow.removeAllViews();
        haRow.addView(makeInfoTile("正在连接 Mr.Li 服务...", Prefs.getServerUrl(this), new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                refreshRemote(true);
            }
        }));
        cinemaRow.removeAllViews();
        cinemaRow.addView(makeCinemaEntryCard("进入 Jellyfin", "打开完整媒体库"));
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
                                haRow.addView(makeInfoTile("无法连接 Mr.Li", "点击重试或进设置改地址", new View.OnClickListener() {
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
        // Top date + weather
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

        // Top indoor environment pills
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

        // Preserve currently focused HA slot id across periodic refreshes
        String focusedHaTag = null;
        View focused = getCurrentFocus();
        if (focused != null && focused.getTag() instanceof String) {
            focusedHaTag = (String) focused.getTag();
        }

        // Row 2: HA slots (diff-guarded so periodic polls do zero view rebuild when unchanged)
        String haKey = buildHaRenderKey(st);
        View restoreFocusView = null;
        if (!haKey.equals(lastHaRenderKey)) {
            lastHaRenderKey = haKey;
            haHeaderMeta.setText(st.haConfigured ? st.haStatusText : "预览模式（待配置 HA）");
            haRow.removeAllViews();
            if (st.slots.isEmpty()) {
                haRow.addView(makeInfoTile("暂无 HA 设备", "点击刷新", new View.OnClickListener() {
                    @Override
                    public void onClick(View v) {
                        refreshRemote(true);
                    }
                }));
            } else {
                for (final HomeState.HaSlot slot : st.slots) {
                    View tile = makeHaTile(slot);
                    String tag = "ha:" + slot.id;
                    tile.setTag(tag);
                    if (tag.equals(focusedHaTag)) {
                        restoreFocusView = tile;
                    }
                    haRow.addView(tile);
                }
            }
        }

        // Row 3: Jellyfin family-safe ingested items (diff-guarded; toggling a light never rebuilds posters!)
        String cinemaKey = buildCinemaRenderKey(st);
        if (!cinemaKey.equals(lastCinemaRenderKey)) {
            lastCinemaRenderKey = cinemaKey;
            StringBuilder cm = new StringBuilder();
            if (!st.cinemaStatusText.isEmpty()) cm.append(st.cinemaStatusText);
            if (!st.ratingPolicy.isEmpty()) {
                if (cm.length() > 0) cm.append(" · ");
                cm.append(st.ratingPolicy);
            }
            cinemaHeaderMeta.setText(cm.length() > 0 ? cm.toString() : "分级合规过滤");

            cinemaRow.removeAllViews();
            String baseUrl = Prefs.getServerUrl(this);
            for (final HomeState.CinemaItem item : st.cinemaItems) {
                View posterCard = makePosterCard(item, baseUrl);
                String tag = "movie:" + item.id;
                posterCard.setTag(tag);
                if (tag.equals(focusedHaTag)) {
                    restoreFocusView = posterCard;
                }
                cinemaRow.addView(posterCard);
            }
            cinemaRow.addView(makeCinemaEntryCard(
                    st.cinemaItems.isEmpty() ? "打开 Jellyfin" : "进入完整库 →",
                    st.cinemaOnline ? "查看全部影片" : "打开 Jellyfin 客户端"
            ));
        }

        if (restoreFocusView != null) {
            restoreFocusView.requestFocus();
        }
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
        sb.append(st.cinemaOnline).append('|').append(st.cinemaStatusText).append('|')
                .append(st.ratingPolicy).append('|');
        for (HomeState.CinemaItem it : st.cinemaItems) {
            sb.append(it.id).append(':').append(it.title).append(':')
                    .append(it.subtitle).append(':').append(it.progressPercent).append(';');
        }
        return sb.toString();
    }

    private View makeHaTile(final HomeState.HaSlot slot) {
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
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                UiKit.dp(this, 138), UiKit.dp(this, 68));
        lp.rightMargin = UiKit.dp(this, 12);
        tile.setLayoutParams(lp);
        tile.setPadding(UiKit.dp(this, 14), UiKit.dp(this, 10), UiKit.dp(this, 14), UiKit.dp(this, 10));
        UiKit.attachFocusScale(tile, 1.05f);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(slotIconPrefix(slot.id) + slot.title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(14);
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

    private View makeInfoTile(String title, String sub, View.OnClickListener onClick) {
        LinearLayout tile = new LinearLayout(this);
        tile.setOrientation(LinearLayout.VERTICAL);
        tile.setGravity(Gravity.CENTER_VERTICAL);
        tile.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                UiKit.dp(this, 220), UiKit.dp(this, 68));
        lp.rightMargin = UiKit.dp(this, 12);
        tile.setLayoutParams(lp);
        tile.setPadding(UiKit.dp(this, 14), UiKit.dp(this, 10), UiKit.dp(this, 14), UiKit.dp(this, 10));
        UiKit.attachFocusScale(tile, 1.04f);
        tile.setOnClickListener(onClick);

        TextView t = new TextView(this);
        t.setText(title);
        t.setTextColor(UiKit.COLOR_TEXT);
        t.setTextSize(14);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        tile.addView(t);

        TextView s = new TextView(this);
        s.setText(sub);
        s.setTextColor(UiKit.COLOR_SUBTEXT);
        s.setTextSize(11);
        s.setSingleLine(true);
        s.setEllipsize(TextUtils.TruncateAt.END);
        tile.addView(s);
        return tile;
    }

    private View makePosterCard(final HomeState.CinemaItem item, final String baseUrl) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        int cardW = UiKit.dp(this, 132);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                cardW, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.rightMargin = UiKit.dp(this, 12);
        card.setLayoutParams(lp);
        card.setPadding(UiKit.dp(this, 6), UiKit.dp(this, 6), UiKit.dp(this, 6), UiKit.dp(this, 8));
        UiKit.attachFocusScale(card, 1.05f);

        FrameLayout posterBox = new FrameLayout(this);
        int imgW = UiKit.dp(this, 120);
        int imgH = UiKit.dp(this, 168);
        posterBox.setLayoutParams(new LinearLayout.LayoutParams(imgW, imgH));
        posterBox.setBackgroundColor(Color.parseColor("#0F172A"));

        final ImageView iv = new ImageView(this);
        iv.setScaleType(ImageView.ScaleType.CENTER_CROP);
        iv.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        posterBox.addView(iv);

        // Rating badge at top-right
        if (item.rating != null && !item.rating.isEmpty()) {
            TextView badge = new TextView(this);
            badge.setText(item.rating);
            badge.setTextColor(UiKit.COLOR_TEXT);
            badge.setTextSize(10);
            badge.setTypeface(Typeface.DEFAULT_BOLD);
            badge.setBackground(UiKit.roundRect(
                    Color.argb(200, 11, 15, 23), UiKit.COLOR_BORDER, UiKit.dp(this, 1), UiKit.dp(this, 6)));
            badge.setPadding(UiKit.dp(this, 6), UiKit.dp(this, 2), UiKit.dp(this, 6), UiKit.dp(this, 2));
            FrameLayout.LayoutParams bLp = new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            bLp.gravity = Gravity.TOP | Gravity.END;
            bLp.topMargin = UiKit.dp(this, 5);
            bLp.rightMargin = UiKit.dp(this, 5);
            badge.setLayoutParams(bLp);
            posterBox.addView(badge);
        }

        // Thin watch-resume progress bar at bottom of poster
        if (item.progressPercent > 0) {
            View track = new View(this);
            track.setBackgroundColor(Color.argb(180, 15, 23, 42));
            FrameLayout.LayoutParams tLp = new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, UiKit.dp(this, 4));
            tLp.gravity = Gravity.BOTTOM;
            track.setLayoutParams(tLp);
            posterBox.addView(track);

            View fill = new View(this);
            fill.setBackgroundColor(UiKit.COLOR_ACCENT);
            int fillW = Math.max(UiKit.dp(this, 8), imgW * item.progressPercent / 100);
            FrameLayout.LayoutParams fLp = new FrameLayout.LayoutParams(fillW, UiKit.dp(this, 4));
            fLp.gravity = Gravity.BOTTOM | Gravity.START;
            fill.setLayoutParams(fLp);
            posterBox.addView(fill);
        }

        card.addView(posterBox);

        TextView tvTitle = new TextView(this);
        tvTitle.setText(item.title);
        tvTitle.setTextColor(UiKit.COLOR_TEXT);
        tvTitle.setTextSize(12);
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
        tvSub.setTextSize(10);
        tvSub.setSingleLine(true);
        tvSub.setEllipsize(TextUtils.TruncateAt.END);
        card.addView(tvSub);

        // Async poster load (LruCache -> disk cache -> HTTP)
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

    private View makeCinemaEntryCard(String title, String sub) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setGravity(Gravity.CENTER);
        card.setBackground(UiKit.focusCardDrawable(
                this, UiKit.COLOR_CARD, UiKit.COLOR_CARD_FOCUSED, UiKit.COLOR_BORDER, 12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                UiKit.dp(this, 132), UiKit.dp(this, 212));
        lp.rightMargin = UiKit.dp(this, 12);
        card.setLayoutParams(lp);
        card.setPadding(UiKit.dp(this, 10), UiKit.dp(this, 10), UiKit.dp(this, 10), UiKit.dp(this, 10));
        UiKit.attachFocusScale(card, 1.05f);

        TextView icon = new TextView(this);
        icon.setText("▶");
        icon.setTextColor(UiKit.COLOR_ACCENT);
        icon.setTextSize(28);
        card.addView(icon);

        TextView t = new TextView(this);
        t.setText(title);
        t.setTextColor(UiKit.COLOR_TEXT);
        t.setTextSize(13);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        t.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams tLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        tLp.topMargin = UiKit.dp(this, 10);
        t.setLayoutParams(tLp);
        card.addView(t);

        TextView s = new TextView(this);
        s.setText(sub);
        s.setTextColor(UiKit.COLOR_SUBTEXT);
        s.setTextSize(11);
        s.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams sLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        sLp.topMargin = UiKit.dp(this, 4);
        s.setLayoutParams(sLp);
        card.addView(s);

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

    private void showAllAppsDialog() {
        if (allApps.isEmpty()) {
            allApps = XgimiHelper.loadAllLaunchableApps(this);
        }
        final String[] names = new String[allApps.size()];
        for (int i = 0; i < allApps.size(); i++) {
            XgimiHelper.AppEntry a = allApps.get(i);
            names[i] = a.label + (a.isSystem ? "  [系统]" : "");
        }
        new AlertDialog.Builder(this)
                .setTitle("全部应用（共 " + allApps.size() + " 个）")
                .setItems(names, new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface dialog, int which) {
                        XgimiHelper.AppEntry app = allApps.get(which);
                        if (!XgimiHelper.launchApp(MainActivity.this, app.packageName)) {
                            toast("无法启动 " + app.label);
                        }
                    }
                })
                .setNegativeButton("关闭", null)
                .show();
    }

    private void showSettingsDialog() {
        String pinned = Prefs.getPinnedFocusComponent(this);
        String pinnedDesc = (pinned == null || pinned.isEmpty()) ? "自动探测" : pinned;
        String[] options = new String[] {
                "立即刷新 HA 与影院状态",
                "设置 Mr.Li 服务端地址 (" + Prefs.getServerUrl(this) + ")",
                "探测并绑定极米「对焦 / 梯形校正」入口 (" + pinnedDesc + ")",
                "打开系统无障碍设置（开启遥控器主页键接管）",
                "打开系统设置（Wi-Fi / 蓝牙 / 投影）"
        };
        new AlertDialog.Builder(this)
                .setTitle("Mr.Li 影院桌面设置")
                .setItems(options, new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface dialog, int which) {
                        if (which == 0) {
                            toast("正在刷新...");
                            refreshRemote(true);
                        } else if (which == 1) {
                            showEditServerUrlDialog();
                        } else if (which == 2) {
                            showProbeProjectionDialog();
                        } else if (which == 3) {
                            openAndroidSetting(Settings.ACTION_ACCESSIBILITY_SETTINGS, "系统未开放无障碍设置入口");
                        } else if (which == 4) {
                            openAndroidSetting(Settings.ACTION_SETTINGS, "无法打开系统设置");
                        }
                    }
                })
                .setNegativeButton("关闭", null)
                .show();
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
                        refreshRemote(true);
                    }
                })
                .setNegativeButton("取消", null)
                .show();
    }

    private void showProbeProjectionDialog() {
        final List<XgimiHelper.ActivityCandidate> cands = XgimiHelper.discoverProjectionActivities(this);
        if (cands.isEmpty()) {
            toast("未探测到可公开启动的极米设置 Activity，将使用系统默认设置");
            return;
        }
        String[] labels = new String[cands.size()];
        for (int i = 0; i < cands.size(); i++) {
            labels[i] = cands.get(i).displayText();
        }
        new AlertDialog.Builder(this)
                .setTitle("选择极米对焦/校正入口（共 " + cands.size() + " 项）")
                .setItems(labels, new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface dialog, int which) {
                        final XgimiHelper.ActivityCandidate c = cands.get(which);
                        new AlertDialog.Builder(MainActivity.this)
                                .setTitle(c.displayText())
                                .setItems(new String[] { "先试打开一下", "绑定到首页「对焦/校正」按钮" },
                                        new DialogInterface.OnClickListener() {
                                            @Override
                                            public void onClick(DialogInterface d, int action) {
                                                if (action == 0) {
                                                    if (!XgimiHelper.launchComponent(MainActivity.this, c.flatName())) {
                                                        toast("该入口需要系统权限，换一个试试");
                                                    }
                                                } else {
                                                    String shortLabel = (c.label != null && !c.label.isEmpty() && c.label.length() <= 6)
                                                            ? c.label : "对焦/校正";
                                                    Prefs.setPinnedFocus(MainActivity.this, c.flatName(), shortLabel);
                                                    reloadAppsRow();
                                                    toast("已绑定首页「对焦/校正」按钮");
                                                }
                                            }
                                        })
                                .setNegativeButton("取消", null)
                                .show();
                    }
                })
                .setNeutralButton("恢复自动探测", new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface dialog, int which) {
                        Prefs.setPinnedFocus(MainActivity.this, "", "");
                        reloadAppsRow();
                        toast("已恢复自动探测");
                    }
                })
                .setNegativeButton("关闭", null)
                .show();
    }

    private void openAndroidSetting(String action, String errMsg) {
        try {
            Intent intent = new Intent(action);
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(intent);
        } catch (Exception e) {
            toast(errMsg);
        }
    }

    private void toast(String msg) {
        if (msg == null || msg.isEmpty()) return;
        Toast.makeText(this, msg, Toast.LENGTH_SHORT).show();
    }
}
