package com.mrli.launcher;

import android.content.Context;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.StateListDrawable;
import android.util.TypedValue;
import android.view.View;

public final class UiKit {
    public static final int COLOR_BG = Color.parseColor("#0B0F17");
    public static final int COLOR_CARD = Color.parseColor("#161E2E");
    public static final int COLOR_CARD_FOCUSED = Color.parseColor("#213049");
    public static final int COLOR_CARD_ACTIVE = Color.parseColor("#1F332B");
    public static final int COLOR_CARD_ACTIVE_FOCUSED = Color.parseColor("#28463B");
    public static final int COLOR_CARD_CINEMA = Color.parseColor("#241F3D");
    public static final int COLOR_CARD_CINEMA_FOCUSED = Color.parseColor("#352E5B");
    public static final int COLOR_PILL = Color.parseColor("#141B29");
    public static final int COLOR_BORDER = Color.parseColor("#253247");
    public static final int COLOR_BORDER_ACTIVE = Color.parseColor("#10B981");
    public static final int COLOR_BORDER_CINEMA = Color.parseColor("#818CF8");
    public static final int COLOR_FOCUS = Color.parseColor("#38BDF8");
    public static final int COLOR_TEXT = Color.parseColor("#F1F5F9");
    public static final int COLOR_SUBTEXT = Color.parseColor("#94A3B8");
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
