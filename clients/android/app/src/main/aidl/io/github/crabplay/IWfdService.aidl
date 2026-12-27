package io.github.crabplay;

/** What `WfdService` does for the app with the rights of the shell, and nothing else. */
interface IWfdService {
    /** Announces this phone as a Miracast sender that waits on this TCP port; false: Android refused. */
    boolean announce(int port) = 1;
    /** Takes that back. */
    void silence() = 2;
    /** Whether a picture is being sent: Wi-Fi then only searches for networks in short steps. */
    void setStreaming(boolean on) = 3;
    /** The number by which Shizuku ends the service. */
    void destroy() = 16777114;
}
