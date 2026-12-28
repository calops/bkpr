//! Runs one widget on stdin and stdout.
use bkpr_widget_host::{sandbox, serve::serve};

fn main() -> std::io::Result<()> {
    let (input, output) = (std::io::stdin().lock(), std::io::stdout().lock());
    sandbox::enter()?;
    serve(input, output)
}
