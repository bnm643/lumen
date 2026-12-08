// SPDX-License-Identifier: Apache-2.0

fn main() -> cosmic::iced::Result {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("ctl") {
        let rest: Vec<String> = args.collect();
        std::process::exit(lumen::control::ctl(&rest));
    }
    lumen::run()
}
