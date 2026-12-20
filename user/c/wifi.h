/* /dev/wifiN (src/net/wifi/mod.rs). */
#pragma once
struct wifi_status {
    unsigned state, scanning; int signal; unsigned channel, ready, ssid_len;
    unsigned char ssid[32], bssid[6];
    char ifname[16], driver[32], error[98];
};
enum { WIFI_IDLE, WIFI_SEARCHING, WIFI_AUTHENTICATING, WIFI_ASSOCIATING, WIFI_HANDSHAKE, WIFI_CONNECTED };
struct wifi_network { unsigned char ssid[32], ssid_len, security, bssid[6]; int signal; unsigned channel; };
enum { WIFI_OPEN, WIFI_OBSOLETE, WIFI_WPA2, WIFI_WPA3_ONLY, WIFI_ENTERPRISE };
struct wifi_list { unsigned long count; struct wifi_network *buf; };
struct wifi_join { unsigned char ssid_len, password_len, ssid[32], password[64]; };
#define WIFI_STATUS 0x80D05701
#define WIFI_SCAN 0x5702
#define WIFI_NETWORKS 0xC0105703
#define WIFI_CONNECT 0x40625704
#define WIFI_DISCONNECT 0x5705
