package android.os;

/** A numbered descriptor; nothing real is behind it. */
public class ParcelFileDescriptor {
    public interface Creator {
        ParcelFileDescriptor createFromParcel(Parcel parcel);
    }

    public static final Creator CREATOR = parcel -> adoptFd(parcel.descriptors.remove());

    private final int fd;

    private ParcelFileDescriptor(int fd) {
        this.fd = fd;
    }

    public static ParcelFileDescriptor adoptFd(int fd) {
        return new ParcelFileDescriptor(fd);
    }

    public void writeToParcel(Parcel parcel, int flags) {
        parcel.descriptors.add(fd);
    }

    public int detachFd() {
        return fd;
    }

    public void close() throws java.io.IOException {
        CLOSED.add(fd);
    }

    /** Every descriptor that was closed here. */
    public static final java.util.Set<Integer> CLOSED =
            java.util.concurrent.ConcurrentHashMap.newKeySet();
}
