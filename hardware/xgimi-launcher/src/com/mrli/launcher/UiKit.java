package com.mrli.launcher;

import android.content.Context;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.StateListDrawable;
import android.util.TypedValue;
import android.view.View;
import android.widget.TextView;

public final class UiKit {
    public static final int COLOR_BG = Color.parseColor("#0B0F17");
    // Translucent dark-glass cards so Bing wallpapers glow through while keeping text razor-sharp
    public static final int COLOR_CARD = Color.argb(188, 15, 23, 42);
    public static final int COLOR_CARD_FOCUSED = Color.argb(232, 30, 52, 86);
    public static final int COLOR_CARD_ACTIVE = Color.argb(204, 20, 56, 44);
    public static final int COLOR_CARD_ACTIVE_FOCUSED = Color.argb(236, 26, 78, 62);
    public static final int COLOR_CARD_CINEMA = Color.argb(204, 38, 30, 72);
    public static final int COLOR_CARD_CINEMA_FOCUSED = Color.argb(236, 56, 46, 108);
    public static final int COLOR_DRAWER = Color.argb(226, 11, 15, 24);
    public static final int COLOR_PILL = Color.argb(176, 11, 15, 24);
    public static final int COLOR_BORDER = Color.argb(46, 255, 255, 255);
    public static final int COLOR_BORDER_ACTIVE = Color.parseColor("#10B981");
    public static final int COLOR_BORDER_CINEMA = Color.parseColor("#818CF8");
    public static final int COLOR_FOCUS = Color.parseColor("#38BDF8");
    public static final int COLOR_TEXT = Color.parseColor("#F8FAFC");
    public static final int COLOR_SUBTEXT = Color.parseColor("#CBD5E1");
    public static final int COLOR_ACCENT = Color.parseColor("#38BDF8");
    public static final int COLOR_OK = Color.parseColor("#34D399");
    public static final int COLOR_WARN = Color.parseColor("#FBBF24");

    private UiKit() {}

    public static int dp(Context ctx, int dp) {
        return Math.round(TypedValue.applyDimension(
                TypedValue.COMPLEX_UNIT_DIP, dp, ctx.getResources().getDisplayMetrics()));
    }

    public static GradientDrawable roundRect(int fillColor, int strokeColor, int strokePx, int radiusPx) {
        GradientDrawable gd = new GradientDrawable();
        gd.setShape(GradientDrawable.RECTANGLE);
        gd.setColor(fillColor);
        gd.setCornerRadius(radiusPx);
        if (strokePx > 0) {
            gd.setStroke(strokePx, strokeColor);
        }
        return gd;
    }

    /**
     * Multi-stop vertical dark scrim whose opacity adapts automatically to the sampled
     * wallpaper luminance (0.0 = dark night sky, 1.0 = bright snow/sky) so text & cards
     * always stay crisp and high-contrast without costly GPU blur.
     */
    public static GradientDrawable adaptiveWallpaperScrim(float luminance) {
        int topA;
        int midA;
        int botA;
        if (luminance >= 0.55f) {
            // Bright wallpaper (snow, bright sky, light clouds)
            topA = 204; // 80%
            midA = 166; // 65%
            botA = 224; // 88%
        } else if (luminance >= 0.30f) {
            // Balanced daytime / landscape wallpaper
            topA = 176; // 69%
            midA = 128; // 50%
            botA = 206; // 81%
        } else {
            // Dark / night / aurora wallpaper — keep it vivid
            topA = 138; // 54%
            midA = 88;  // 35%
            botA = 178; // 70%
        }
        int[] colors = new int[] {
                Color.argb(topA, 8, 12, 20),
                Color.argb(midA, 8, 12, 20),
                Color.argb(botA, 8, 12, 20)
        };
        GradientDrawable gd = new GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM, colors);
        gd.setGradientType(GradientDrawable.LINEAR_GRADIENT);
        return gd;
    }

    public static void applyTextShadow(TextView tv) {
        tv.setShadowLayer(4f, 0f, 1.5f, Color.argb(210, 0, 0, 0));
    }

    public static StateListDrawable focusCardDrawable(Context ctx, int normalFill, int focusedFill,
                                                      int normalBorder, int radiusDp) {
        int r = dp(ctx, radiusDp);
        int borderNormal = dp(ctx, 1);
        int borderFocus = dp(ctx, 3);
        StateListDrawable sld = new StateListDrawable();
        sld.addState(
                new int[] { android.R.attr.state_focused },
                roundRect(focusedFill, COLOR_FOCUS, borderFocus, r)
        );
        sld.addState(
                new int[] { android.R.attr.state_pressed },
                roundRect(focusedFill, COLOR_FOCUS, borderFocus, r)
        );
        sld.addState(
                new int[] {},
                roundRect(normalFill, normalBorder, borderNormal, r)
        );
        return sld;
    }

    public static void attachFocusScale(final View view, final float scale) {
        // Speed-first on 2GB MStar projectors: pure crisp border highlight via StateListDrawable,
        // zero scale animation frames or GPU overdraw during rapid D-Pad navigation.
        view.setFocusable(true);
        view.setFocusableInTouchMode(true);
    }
}
