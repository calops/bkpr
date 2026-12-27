package android.app;

public abstract class Service extends android.content.Context {
    public abstract android.os.IBinder onBind(android.content.Intent intent);

    public void onDestroy() {}

    @Override public boolean bindService(android.content.Intent service,
            android.content.ServiceConnection connection, int flags) {
        throw new UnsupportedOperationException();
    }

    @Override public void unbindService(android.content.ServiceConnection connection) {
        throw new UnsupportedOperationException();
    }
}
