package io.github.sweetime;

import android.Manifest;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.job.JobInfo;
import android.app.job.JobScheduler;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageInstaller;
import android.content.pm.PackageManager;
import android.graphics.drawable.Icon;
import android.net.Uri;
import android.os.Build;
import android.service.notification.StatusBarNotification;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;

/**
 * Updates from GitHub Releases, as the desktop settings app does: a daily
 * check (with a notification), then the APK is downloaded, checked against
 * the size and SHA-256 GitHub publishes, and handed to the system installer.
 */
final class Updater {
    static final String REPO = "frost-1256/sweet-ime";
    static final String APK = "SweetIME-Android.apk";
    /** Keyboard preference: check automatically (on by default, as on the desktop). */
    static final String AUTO_CHECK = "update_check";
    /** Which releases to offer (CHANNEL_STABLE...); unset follows the running build. */
    static final String UPDATE_CHANNEL = "update_channel";
    static final int CHANNEL_STABLE = 0;
    static final int CHANNEL_BETA = 1;
    static final int CHANNEL_ALPHA = 2;
    /** Sent back to SettingsActivity by the installer session. */
    static final String ACTION_INSTALL_STATUS = "io.github.sweetime.INSTALL_STATUS";
    /** Proves a status intent belongs to the session this activity started. */
    static final String EXTRA_INSTALL_TOKEN = "io.github.sweetime.INSTALL_TOKEN";

    private static final int JOB_ID = 1;
    /** Orders posting the update notification with withdrawing it on a skip. */
    private static final Object NOTIFICATION_LOCK = new Object();
    /** The release of the last update notification posted (guarded by the lock). */
    private static String lastPosted;
    private static final String CHANNEL = "update";
    private static final long CHECK_EVERY_MS = 20L * 3600 * 1000;
    /** A release APK is currently about 76 MB; refuse anything far larger. */
    private static final long MAX_APK_BYTES = 256L * 1024 * 1024;

    private Updater() {}

    /** A published release. */
    static final class Release {
        /** Without the leading v. */
        final String version;
        final String notes;
        final String page;
        /** The APK asset, or null if the release has none. */
        final String apkUrl;
        final long apkSize;
        /** Lowercase hex, or null when GitHub gives no digest. */
        final String apkSha256;

        Release(String version, String notes, String page, String apkUrl, long apkSize, String apkSha256) {
            this.version = version;
            this.notes = notes;
            this.page = page;
            this.apkUrl = apkUrl;
            this.apkSize = apkSize;
            this.apkSha256 = apkSha256;
        }
    }

    // ---- Versions ----

    static String current(Context c) {
        try {
            String v = c.getPackageManager().getPackageInfo(c.getPackageName(), 0).versionName;
            return v != null ? v : "";
        } catch (PackageManager.NameNotFoundException e) {
            return "";
        }
    }

    /** Without the leading `v` and the build metadata after `+`. */
    private static String strip(String v) {
        v = v.trim();
        if (v.startsWith("v")) v = v.substring(1);
        return v.split("\\+", 2)[0];
    }

    /** `1.2.3` as numbers; a pre-release suffix is ignored. */
    private static long[] parse(String v) {
        String core = strip(v).split("-", 2)[0];
        String[] parts = core.split("\\.");
        long[] out = new long[Math.max(parts.length, 3)];
        for (int i = 0; i < parts.length; i++) {
            try {
                out[i] = Long.parseLong(parts[i]);
            } catch (NumberFormatException e) {
                out[i] = 0;
            }
        }
        return out;
    }

    /**
     * Semantic Versioning precedence: 1.0.0-beta.2 < 1.0.0-beta.10 < 1.0.0.
     * Same as compare_versions in crates/settings/src/update.rs.
     */
    static int compare(String a, String b) {
        long[] x = parse(a);
        long[] y = parse(b);
        for (int i = 0; i < Math.max(x.length, y.length); i++) {
            long m = i < x.length ? x[i] : 0;
            long n = i < y.length ? y[i] : 0;
            if (m != n) return Long.compare(m, n);
        }
        String[] pa = strip(a).split("-", 2);
        String[] pb = strip(b).split("-", 2);
        // A release follows its pre-releases (1.0.0-alpha.1 -> 1.0.0).
        if (pa.length == 1 || pb.length == 1) return Integer.compare(pb.length, pa.length);
        String[] ia = pa[1].split("\\.");
        String[] ib = pb[1].split("\\.");
        for (int i = 0; i < Math.min(ia.length, ib.length); i++) {
            Long m = number(ia[i]);
            Long n = number(ib[i]);
            int order;
            if (m != null && n != null) order = Long.compare(m, n);
            else if (m != null) order = -1;
            else if (n != null) order = 1;
            else order = ia[i].compareTo(ib[i]);
            if (order != 0) return order;
        }
        return Integer.compare(ia.length, ib.length);
    }

    private static Long number(String s) {
        if (s.isEmpty() || !s.chars().allMatch(Character::isDigit)) return null;
        try {
            return Long.parseLong(s);
        } catch (NumberFormatException e) {
            return null;
        }
    }

    /** Alpha pre-releases are on the alpha channel, other pre-releases (beta, rc) on beta. */
    static int channelOf(String version) {
        String[] parts = strip(version).split("-", 2);
        if (parts.length == 1) return CHANNEL_STABLE;
        return parts[1].startsWith("alpha") ? CHANNEL_ALPHA : CHANNEL_BETA;
    }

    static boolean isNewer(String latest, String current) {
        return compare(latest, current) > 0;
    }

    private static boolean isPrerelease(String v) {
        return v.split("\\+", 2)[0].contains("-");
    }

    // ---- Check ----

    /**
     * Fetches the newest release on `channel`, preferring one with the APK.
     * Blocks; not on the UI thread.
     */
    static Release fetchLatest(int channel) throws IOException {
        String base = "https://api.github.com/repos/" + REPO + "/releases";
        try {
            if (channel == CHANNEL_STABLE) return parse(new JSONObject(get(base + "/latest")));
            JSONArray list = new JSONArray(get(base + "?per_page=30"));
            Release newest = null;
            Release newestApk = null;
            for (int i = 0; i < list.length(); i++) {
                JSONObject v = list.getJSONObject(i);
                if (v.optBoolean("draft", false)) continue;
                Release r = parse(v);
                if (channelOf(r.version) > channel) continue;
                if (newest == null || compare(r.version, newest.version) > 0) newest = r;
                if (r.apkUrl != null && (newestApk == null || compare(r.version, newestApk.version) > 0)) {
                    newestApk = r;
                }
            }
            if (newestApk != null) return newestApk;
            if (newest != null) return newest;
            throw new IOException("リリースがありません");
        } catch (org.json.JSONException e) {
            throw new IOException("応答を読めません: " + e.getMessage());
        }
    }

    private static final int MAX_METADATA_BYTES = 2 * 1024 * 1024;

    private static String get(String url) throws IOException {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        c.setInstanceFollowRedirects(false);
        c.setConnectTimeout(20000);
        c.setReadTimeout(20000);
        c.setRequestProperty("Accept", "application/vnd.github+json");
        c.setRequestProperty("User-Agent", "sweet-ime-updater");
        try {
            int code = c.getResponseCode();
            if (code != 200) throw new IOException("HTTP " + code);
            ByteArrayOutputStream body = new ByteArrayOutputStream();
            try (InputStream in = c.getInputStream()) {
                byte[] buf = new byte[1 << 14];
                int n;
                int total = 0;
                while ((n = in.read(buf)) != -1) {
                    total += n;
                    if (total > MAX_METADATA_BYTES) throw new IOException("応答が大きすぎます");
                    body.write(buf, 0, n);
                }
            }
            return body.toString("UTF-8");
        } finally {
            c.disconnect();
        }
    }

    private static Release parse(JSONObject v) throws org.json.JSONException {
        String tag = v.getString("tag_name");
        String prefix = "https://github.com/" + REPO + "/releases/download/";
        String url = null;
        long size = 0;
        String sha = null;
        JSONArray assets = v.optJSONArray("assets");
        for (int i = 0; assets != null && i < assets.length(); i++) {
            JSONObject a = assets.getJSONObject(i);
            String u = a.optString("browser_download_url", "");
            if (!APK.equals(a.optString("name")) || !u.startsWith(prefix)) continue;
            url = u;
            size = a.optLong("size", 0);
            String digest = a.optString("digest", "");
            if (digest.startsWith("sha256:")) sha = digest.substring(7).toLowerCase(java.util.Locale.ROOT);
        }
        return new Release(tag.startsWith("v") ? tag.substring(1) : tag, plain(v.optString("body", "")),
                v.optString("html_url", ""), url, size, sha);
    }

    /**
     * Release notes (Markdown) as plain text: headings and list items stay,
     * emphasis marks go, and tables and the changelog link are dropped.
     */
    static String plain(String markdown) {
        StringBuilder out = new StringBuilder();
        boolean blank = true;
        for (String line : markdown.replace("\r", "").split("\n")) {
            String t = line.trim();
            if (t.startsWith("|") || t.startsWith("**Full Changelog**")) continue;
            if (t.isEmpty()) {
                if (!blank) out.append('\n');
                blank = true;
                continue;
            }
            t = t.replaceAll("^#+\\s*", "").replaceAll("^[-*]\\s+", "・").replace("**", "").replace("`", "");
            if (t.isEmpty()) continue;
            out.append(t).append('\n');
            blank = false;
        }
        return out.toString().trim();
    }

    // ---- Remembered state ----

    private static SharedPreferences state(Context c) {
        return c.getSharedPreferences("update", Context.MODE_PRIVATE);
    }

    static boolean autoCheck(Context c) {
        return Prefs.flag(c, AUTO_CHECK, true);
    }

    /** The channel to check: by default the one of the running build. */
    static int channel(Context c) {
        return Prefs.number(c, UPDATE_CHANNEL, channelOf(current(c)));
    }

    static boolean due(Context c) {
        return System.currentTimeMillis() - state(c).getLong("last_check", 0) >= CHECK_EVERY_MS;
    }

    static void checked(Context c) {
        state(c).edit().putLong("last_check", System.currentTimeMillis()).apply();
    }

    /** The version the user chose to skip, or "". */
    static String skipped(Context c) {
        return state(c).getString("skip", "");
    }

    /**
     * Skips `version` and withdraws its notification, which is tagged with
     * its version: a newer release's stays, and one still being posted goes.
     */
    static void skip(Context c, String version) {
        state(c).edit().putString("skip", version).apply();
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        if (nm == null) return;
        synchronized (NOTIFICATION_LOCK) {
            nm.cancel(version, JOB_ID);
        }
    }

    /** Whether `r` is worth offering: newer, and not skipped. */
    static boolean offer(Context c, Release r) {
        return r.apkUrl != null && isNewer(r.version, current(c)) && !r.version.equals(skipped(c));
    }

    // ---- Daily check ----

    /** Schedules (or cancels) the daily check to follow the setting. */
    static void schedule(Context c) {
        JobScheduler js = c.getSystemService(JobScheduler.class);
        if (js == null) return;
        if (!autoCheck(c)) {
            js.cancel(JOB_ID);
            return;
        }
        if (js.getPendingJob(JOB_ID) != null) return;
        try {
            js.schedule(new JobInfo.Builder(JOB_ID, new ComponentName(c, UpdateJob.class))
                    // The check is one small request; the download waits for the user.
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPeriodic(CHECK_EVERY_MS)
                    .setPersisted(true)
                    .build());
        } catch (RuntimeException e) {
            // Only the background check is lost; the settings still check.
            android.util.Log.w("SweetIME", "update check not scheduled", e);
        }
    }

    /** Tells the user about `r` in a notification that opens the settings. */
    static void notifyAvailable(Context c, Release r) {
        if (Build.VERSION.SDK_INT >= 33 && c.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED) {
            return;
        }
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel(CHANNEL, "アップデート",
                NotificationManager.IMPORTANCE_DEFAULT));
        Intent open = new Intent(c, SettingsActivity.class).putExtra("page", "about");
        PendingIntent pi = PendingIntent.getActivity(c, 0, open,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
        // The data keeps one release's Skip apart from another's.
        Intent skip = new Intent(c, UpdateSkipReceiver.class)
                .setData(Uri.fromParts("version", r.version, null))
                .putExtra(UpdateSkipReceiver.EXTRA_VERSION, r.version);
        PendingIntent skipIntent = PendingIntent.getBroadcast(c, 0, skip,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
        Notification n = new Notification.Builder(c, CHANNEL)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle("Sweet IME " + r.version + " があります")
                .setContentText("タップして更新します")
                .setContentIntent(pi)
                .addAction(new Notification.Action.Builder(
                        Icon.createWithResource(c, android.R.drawable.ic_menu_close_clear_cancel),
                        "このバージョンをスキップ", skipIntent).build())
                .setAutoCancel(true)
                .build();
        synchronized (NOTIFICATION_LOCK) {
            // Skipped while the check ran.
            if (r.version.equals(skipped(c))) return;
            // One update notification: an older release's gives way, also
            // one this process posted that the system has not shown yet.
            if (lastPosted != null && !lastPosted.equals(r.version)) nm.cancel(lastPosted, JOB_ID);
            for (StatusBarNotification old : nm.getActiveNotifications()) {
                if (old.getId() == JOB_ID && !r.version.equals(old.getTag())) {
                    nm.cancel(old.getTag(), JOB_ID);
                }
            }
            nm.notify(r.version, JOB_ID, n);
            lastPosted = r.version;
        }
    }

    // ---- Download and install ----

    interface Progress {
        void onProgress(long done, long total);
    }

    /** Downloads the APK of `r` and checks its size and hash. Blocks. */
    static File download(Context c, Release r, Progress progress) throws IOException {
        File dir = new File(c.getCacheDir(), "update");
        File[] old = dir.listFiles();
        if (old != null) {
            for (File f : old) f.delete();
        }
        if (!dir.exists() && !dir.mkdirs()) throw new IOException("mkdir " + dir);
        String version = r.version.replaceAll("[^A-Za-z0-9._-]", "_");
        File out = new File(dir, "SweetIME-Android-" + version + ".apk");
        HttpURLConnection conn = (HttpURLConnection) new URL(r.apkUrl).openConnection();
        conn.setInstanceFollowRedirects(true);
        conn.setConnectTimeout(20000);
        conn.setReadTimeout(30000);
        MessageDigest sha;
        try {
            sha = MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            throw new IOException(e);
        }
        long done = 0;
        try {
            int code = conn.getResponseCode();
            if (code != 200) throw new IOException("HTTP " + code);
            long total = r.apkSize > 0 ? r.apkSize : conn.getContentLengthLong();
            if (r.apkSize > MAX_APK_BYTES || total > MAX_APK_BYTES) {
                throw new IOException("APK が大きすぎます");
            }
            try (InputStream in = conn.getInputStream(); OutputStream o = new FileOutputStream(out)) {
                byte[] buf = new byte[1 << 16];
                int n;
                while ((n = in.read(buf)) != -1) {
                    done += n;
                    if (done > MAX_APK_BYTES) throw new IOException("APK が大きすぎます");
                    o.write(buf, 0, n);
                    sha.update(buf, 0, n);
                    progress.onProgress(done, total);
                }
            }
        } catch (IOException | RuntimeException e) {
            out.delete();
            throw e;
        } finally {
            conn.disconnect();
        }
        if (r.apkSize > 0 && done != r.apkSize) {
            out.delete();
            throw new IOException("ダウンロードしたファイルのサイズが違います(" + done + " / " + r.apkSize + " バイト)");
        }
        if (r.apkSha256 != null) {
            StringBuilder hex = new StringBuilder();
            for (byte b : sha.digest()) hex.append(String.format("%02x", b));
            if (!hex.toString().equals(r.apkSha256)) {
                out.delete();
                throw new IOException("ダウンロードしたファイルのハッシュが一致しません");
            }
        }
        return out;
    }

    /**
     * Hands `apk` to the system installer. Its status (including the
     * confirmation to show) comes back to SettingsActivity as
     * ACTION_INSTALL_STATUS. Returns the session id so the activity can
     * reject status intents from other apps. Blocks while the APK is copied.
     */
    static int install(Context c, File apk, String token,
                       java.util.function.IntConsumer onSession) throws IOException {
        PackageInstaller pi = c.getPackageManager().getPackageInstaller();
        PackageInstaller.SessionParams params =
                new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(c.getPackageName());
        if (Build.VERSION.SDK_INT >= 31) {
            // Updates ask the installer for confirmation; the user still sees
            // the system prompt before the APK is installed.
            params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_REQUIRED);
        }
        int id = pi.createSession(params);
        try {
            // Record the id before commit: the installer can deliver
            // STATUS_PENDING_USER_ACTION as soon as the session is committed.
            onSession.accept(id);
            try (PackageInstaller.Session s = pi.openSession(id)) {
                try (InputStream in = new FileInputStream(apk);
                        OutputStream out = s.openWrite("base.apk", 0, apk.length())) {
                    byte[] buf = new byte[1 << 16];
                    int n;
                    while ((n = in.read(buf)) != -1) out.write(buf, 0, n);
                    s.fsync(out);
                }
                Intent status = new Intent(c, SettingsActivity.class).setAction(ACTION_INSTALL_STATUS)
                        .putExtra(EXTRA_INSTALL_TOKEN, token);
                PendingIntent p = PendingIntent.getActivity(c, id, status,
                        PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE);
                s.commit(p.getIntentSender());
            }
        } catch (IOException | RuntimeException e) {
            pi.abandonSession(id);
            throw e;
        } finally {
            apk.delete();
        }
        return id;
    }

    static String describe(Exception e) {
        if (e instanceof java.net.UnknownHostException) {
            return "サーバーに接続できません。インターネット接続と、このアプリのネットワークアクセスが"
                    + "許可されているかを確認してください。";
        }
        return e.getMessage() != null ? e.getMessage() : e.toString();
    }
}
