package android.os;

/** Holds the text and descriptors written to it. */
public final class Parcel {
    private final java.util.Queue<String> texts = new java.util.ArrayDeque<>();
    final java.util.Queue<Integer> descriptors = new java.util.ArrayDeque<>();

    public static Parcel obtain() {
        return new Parcel();
    }

    public void writeString(String text) {
        texts.add(text);
    }

    public String readString() {
        return texts.poll();
    }

    public void recycle() {}
}
