package com.mrli.launcher;

import android.accessibilityservice.AccessibilityService;
import android.content.Intent;
import android.view.KeyEvent;
import android.view.accessibility.AccessibilityEvent;

/**
 * Optional accessibility service (disabled by default until enabled by the user in
 * Android Accessibility settings). Intercepts the remote Home button andXGIMI stock
 * home pops so the lightweight launcher stays in control without needing ADB or
 * disabling system packages.
 */
public class HomeKeyService extends AccessibilityService {
    private static final String XGIMI_STOCK_HOME = "com.xgimi.home";
    private static final String XGIMI_STOCK_LAUNCHER = "com.xgimi.launcher";
    private long lastRedirectMs = 0L;

    @Override
    protected boolean onKeyEvent(KeyEvent event) {
        if (event != null
                && event.getKeyCode() == KeyEvent.KEYCODE_HOME
                && event.getAction() == KeyEvent.ACTION_UP) {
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
        if (XGIMI_STOCK_HOME.equals(pkg) || XGIMI_STOCK_LAUNCHER.equals(pkg)) {
            long now = System.currentTimeMillis();
            if (now - lastRedirectMs > 800L) {
                lastRedirectMs = now;
                bringLauncherToFront();
            }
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
