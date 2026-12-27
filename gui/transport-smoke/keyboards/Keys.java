package dev.bkpr.fixture.ime;

import android.inputmethodservice.InputMethodService;
import android.text.InputType;
import android.util.Log;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.LinearLayout;

public final class Keys extends InputMethodService {
    private static final String TAG = "BkprFixtureIme";
    private static final String EDITOR = "dev.bkpr";
    private static final String SERVICE = "dev.bkpr.fixture.ime";

    @Override public boolean onEvaluateFullscreenMode() {
        return false;
    }

    @Override public void onStartInput(EditorInfo editor, boolean restarting) {
        super.onStartInput(editor, restarting);
        if (EDITOR.equals(editor.packageName) && editor.inputType != InputType.TYPE_NULL) {
            Log.i(TAG, getPackageName() + " start " + EDITOR);
        }
    }

    // The default callbacks finish an open word; leaving that to Android is just as valid.
    @Override public void onFinishInput() {
    }

    @Override public void onFinishInputView(boolean finishingInput) {
    }

    @Override public View onCreateInputView() {
        boolean first = getPackageName().equals(SERVICE + ".a");
        String letter = first ? "x" : "y";
        String other = SERVICE + (first ? ".b/" : ".a/") + Keys.class.getName();
        LinearLayout row = new LinearLayout(this);
        addKey(row, letter, "letter", connection -> connection.commitText(letter, 1));
        addKey(row, "Word", "word", connection -> connection.setComposingText(letter + letter, 1));
        addKey(row, "Del", "delete", connection -> connection.deleteSurroundingText(1, 0));
        addKey(row, "Send", "send", connection -> connection.performEditorAction(EditorInfo.IME_ACTION_SEND));
        addKey(row, "Swap", "switch", connection -> switchInputMethod(other));
        addKey(row, "Picker", "picker", connection -> getSystemService(InputMethodManager.class).showInputMethodPicker());
        return row;
    }

    private void addKey(LinearLayout row, String label, String action, java.util.function.Consumer<InputConnection> press) {
        Button button = new Button(this);
        button.setAllCaps(false);
        button.setText(label);
        button.setOnClickListener(view -> {
            EditorInfo editor = getCurrentInputEditorInfo();
            InputConnection connection = getCurrentInputConnection();
            if (editor != null && EDITOR.equals(editor.packageName) && connection != null) {
                Log.i(TAG, getPackageName() + " key " + action);
                press.accept(connection);
            }
        });
        int height = Math.round(96 * getResources().getDisplayMetrics().density);
        row.addView(button, new LinearLayout.LayoutParams(0, height, 1));
    }
}
