//! Runs one widget on stdin and stdout.
use bkpr_widget_host::{sandbox, serve::serve};

#[expect(unsafe_code, reason = "enters the sandbox before anything is open")]
fn main() -> std::io::Result<()> {
    let (input, output) = (std::io::stdin().lock(), std::io::stdout().lock());
    // SAFETY: the process has opened nothing yet; it only uses the standard streams.
    unsafe { sandbox::enter()? };
    serve(input, output)
}
