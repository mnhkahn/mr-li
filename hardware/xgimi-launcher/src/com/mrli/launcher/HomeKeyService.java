package com.mrli.launcher;

import android.accessibilityservice.AccessibilityService;
import android.content.Intent;
import android.view.KeyEvent;
import android.view.accessibility.AccessibilityEvent;

/**
 * Optional accessibility service (enabled by user in Accessibility settings).
 * Intercepts the remote Home button and stock XGIMI launcher pops so the lightweight
 * launcher stays in control without ADB. Respects explicit user navigation to the stock
 * XGIMI home screen via the "极米原桌面" button in the All-Apps drawer.
 */
public class HomeKeyService extends AccessibilityService {
    public static final String XGIMI_STOCK_HOME = "com.xgimi.home";
    public static final String XGIMI_STOCK_LAUNCHER = "com.xgimi.launcher";

    private static volatile boolean allowStockHome = false;
    private static volatile long allowUntilMs = 0L;
    private long lastRedirectMs = 0L;

    /** Called when user explicitly clicks "极米原桌面" in All-Apps drawer. */
    public static void allowStockHomeSession() {
        allowStockHome = true;
        allowUntilMs = System.currentTimeMillis() + 5000L;
    }

    @Override
    protected boolean onKeyEvent(KeyEvent event) {
        if (event != null
                && event.getKeyCode() == KeyEvent.KEYCODE_HOME
                && event.getAction() == KeyEvent.ACTION_UP) {
            allowStockHome = false;
            bringLauncherToFront();
            return true;
        }
        return super.onKeyEvent(event);
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
        if (event == null || event.getEventType() != AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED) {
            return;
        }
        CharSequence pkgSeq = event.getPackageName();
        if (pkgSeq == null) return;
        String pkg = pkgSeq.toString();
        boolean isStockHome = XGIMI_STOCK_HOME.equals(pkg) || XGIMI_STOCK_LAUNCHER.equals(pkg);

        if (isStockHome) {
            if (allowStockHome) {
                return;
            }
            long now = System.currentTimeMillis();
            if (now - lastRedirectMs > 600L) {
                lastRedirectMs = now;
                bringLauncherToFront();
            }
        } else if (allowStockHome
                && !getPackageName().equals(pkg)
                && System.currentTimeMillis() > allowUntilMs) {
            // User moved away from stock home into another app; resume Home interception
            allowStockHome = false;
        }
    }

    @Override
    public void onInterrupt() {
        // No-op
    }

    private void bringLauncherToFront() {
        Intent intent = new Intent(this, MainActivity.class);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK
                | Intent.FLAG_ACTIVITY_SINGLE_TOP
                | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        try {
            startActivity(intent);
        } catch (Exception ignored) {
        }
    }
}
