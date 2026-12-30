package dev.bkpr.fixture.weblink;

import android.app.Activity;
import android.os.Bundle;
import android.widget.TextView;

public final class LinkActivity extends Activity {
    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        TextView receipt = new TextView(this);
        receipt.setTextSize(24);
        receipt.setText("Native link received\n" + getIntent().getDataString());
        setContentView(receipt);
    }
}
