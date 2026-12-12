#include <gtest/gtest.h>

#include "src/config_http_policy.h"

namespace confighttp::policy {
  TEST(ConfigHttpPolicyTest, UsesLocalhostForDualStackWildcard) {
    EXPECT_EQ(get_web_ui_host_for_local_open({}, false), "localhost");
    EXPECT_EQ(make_web_ui_url(get_web_ui_host_for_local_open({}, false), 47990),
              "https://localhost:47990");
  }

  TEST(ConfigHttpPolicyTest, UsesIpv4LoopbackForIpv4Wildcard) {
    EXPECT_EQ(get_web_ui_host_for_local_open({}, true), "127.0.0.1");
    EXPECT_EQ(get_web_ui_host_for_local_open("0.0.0.0", false), "127.0.0.1");
    EXPECT_EQ(make_web_ui_url(get_web_ui_host_for_local_open("0.0.0.0", false), 47990, "/login"),
              "https://127.0.0.1:47990/login");
  }

  TEST(ConfigHttpPolicyTest, UsesConfiguredIpv4AndIpv6Hosts) {
    EXPECT_EQ(get_web_ui_host_for_local_open("192.168.1.154", false), "192.168.1.154");
    EXPECT_EQ(get_web_ui_host_for_local_open("2001:db8::154", false), "[2001:db8::154]");
    EXPECT_EQ(make_web_ui_url("[2001:db8::154]", 47990, "/login"),
              "https://[2001:db8::154]:47990/login");
  }
}  // namespace confighttp::policy
