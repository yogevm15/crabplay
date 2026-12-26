use gtk::glib;

fn main() -> glib::ExitCode {
    crabplay_client::log_to_stderr();
    crabplay_gnome::app::run()
}
