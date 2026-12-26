#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn cli_parses_optional_log_file_flag() {
    let without = Cli::try_parse_from(["quicstreamer-rx"]).unwrap();
    assert_eq!(without.log_file, None);

    let with_flag =
        Cli::try_parse_from(["quicstreamer-rx", "--log-file", "/tmp/quicstreamer-rx.log"]).unwrap();
    assert_eq!(
        with_flag.log_file,
        Some(PathBuf::from("/tmp/quicstreamer-rx.log"))
    );
}
