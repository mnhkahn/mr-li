package com.mrli.launcher;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;

public final class HomeState {
    public String dateMain = "";
    public String dateSub = "";
    public String dateNote = "";
    public String weatherText = "";
    public String haStatusText = "未连接";
    public boolean haConfigured = false;
    public boolean online = false;

    public final List<EnvRow> envRows = new ArrayList<EnvRow>();
    public final List<HaSlot> slots = new ArrayList<HaSlot>();
    public final List<CinemaItem> cinemaItems = new ArrayList<CinemaItem>();

    public boolean cinemaConfigured = false;
    public boolean cinemaOnline = false;
    public String cinemaStatusText = "";
    public String ratingPolicy = "";

    public static final class EnvRow {
        public final String label;
        public final String value;

        public EnvRow(String label, String value) {
            this.label = label;
            this.value = value;
        }
    }

    public static final class HaSlot {
        public final String id;
        public final String title;
        public final String statusText;
        public final boolean active;
        public final boolean momentary;
        public final boolean placeholder;

        public HaSlot(String id, String title, String statusText,
                      boolean active, boolean momentary, boolean placeholder) {
            this.id = id;
            this.title = title;
            this.statusText = statusText;
            this.active = active;
            this.momentary = momentary;
            this.placeholder = placeholder;
        }
    }

    public static final class CinemaItem {
        public final String id;
        public final String title;
        public final String subtitle;
        public final String kind;
        public final String rating;
        public final String posterUrl;
        public final int progressPercent;
        public final long resumeTicks;

        public CinemaItem(String id, String title, String subtitle, String kind,
                          String rating, String posterUrl, int progressPercent, long resumeTicks) {
            this.id = id;
            this.title = title;
            this.subtitle = subtitle;
            this.kind = kind;
            this.rating = rating;
            this.posterUrl = posterUrl;
            this.progressPercent = progressPercent;
            this.resumeTicks = resumeTicks;
        }
    }

    public static HomeState parse(String rawJson, boolean online) throws Exception {
        JSONObject obj = new JSONObject(rawJson);
        HomeState st = new HomeState();
        st.online = online;
        st.dateMain = obj.optString("date_main", "");
        st.dateSub = obj.optString("date_sub", "");
        st.dateNote = obj.optString("date_note", "");
        st.haConfigured = obj.optBoolean("ha_configured", false);
        st.haStatusText = obj.optString("ha_status_text", online ? "已连接" : "离线缓存");

        JSONObject weather = obj.optJSONObject("weather");
        if (weather != null) {
            String temp = weather.optString("temp_text", "");
            String cond = weather.optString("condition", "");
            StringBuilder wb = new StringBuilder();
            if (!cond.isEmpty()) wb.append(cond);
            if (!temp.isEmpty()) {
                if (wb.length() > 0) wb.append(" ");
                wb.append(temp);
            }
            st.weatherText = wb.toString();
        }

        JSONArray envArr = obj.optJSONArray("env_rows");
        if (envArr != null) {
            for (int i = 0; i < envArr.length(); i++) {
                JSONObject e = envArr.optJSONObject(i);
                if (e != null) {
                    String label = e.optString("label", "").trim();
                    String val = e.optString("value", "").trim();
                    if (!label.isEmpty() && !val.isEmpty()) {
                        st.envRows.add(new EnvRow(label, val));
                    }
                }
            }
        }

        JSONArray slotArr = obj.optJSONArray("slots");
        if (slotArr != null) {
            for (int i = 0; i < slotArr.length(); i++) {
                JSONObject s = slotArr.optJSONObject(i);
                if (s == null) continue;
                String id = s.optString("id", "");
                if (id.isEmpty()) continue;
                // Skip projector self-boot buttons if falling back to /kindle/api/state
                if ("projector_on".equals(id) || "tencent_video".equals(id)) continue;
                if (!s.optBoolean("clickable", true)) continue;
                st.slots.add(new HaSlot(
                        id,
                        s.optString("title", id),
                        s.optString("status_text", ""),
                        s.optBoolean("active", false),
                        s.optBoolean("momentary", false),
                        s.optBoolean("placeholder", false)
                ));
            }
        }

        JSONObject cinema = obj.optJSONObject("cinema");
        if (cinema != null) {
            st.cinemaConfigured = cinema.optBoolean("configured", false);
            st.cinemaOnline = cinema.optBoolean("online", false);
            st.cinemaStatusText = cinema.optString("status_text", "");
            st.ratingPolicy = cinema.optString("rating_policy", "");
            JSONArray items = cinema.optJSONArray("items");
            if (items != null) {
                for (int i = 0; i < items.length(); i++) {
                    JSONObject it = items.optJSONObject(i);
                    if (it == null) continue;
                    String id = it.optString("id", "");
                    if (id.isEmpty()) continue;
                    st.cinemaItems.add(new CinemaItem(
                            id,
                            it.optString("title", "未命名"),
                            it.optString("subtitle", ""),
                            it.optString("kind", "Movie"),
                            it.optString("rating", ""),
                            it.optString("poster_url", ""),
                            it.optInt("progress_percent", 0),
                            it.optLong("resume_ticks", 0L)
                    ));
                }
            }
        } else {
            st.cinemaConfigured = false;
            st.cinemaOnline = false;
            st.cinemaStatusText = "服务端升级到 /tv/api/home 后显示已入库影片";
        }
        return st;
    }
}
