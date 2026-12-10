package io.github.sweetime;

import android.app.job.JobParameters;
import android.app.job.JobService;

/** The daily update check: a notification when a new release is out. */
public final class UpdateJob extends JobService {
    private volatile boolean stopped;
    private Thread worker;

    @Override
    public boolean onStartJob(JobParameters params) {
        stopped = false;
        worker = new Thread(() -> {
            boolean retry = false;
            try {
                Updater.Release r = Updater.fetchLatest(Updater.channel(this));
                if (stopped) return;
                Updater.checked(this);
                if (Updater.offer(this, r)) Updater.notifyAvailable(this, r);
            } catch (Exception e) {
                retry = true;
            }
            if (!stopped) jobFinished(params, retry);
        }, "sweet-ime-update-check");
        worker.start();
        return true;
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        stopped = true;
        if (worker != null) worker.interrupt();
        return true;
    }
}
