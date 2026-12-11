/**
 * @file src/tls_client_identity.cpp
 * @brief Certificate-bound GameStream transport authorization.
 */
#include "tls_client_identity.h"

#include <algorithm>
#include <chrono>
#include <functional>
#include <mutex>
#include <unordered_set>

namespace nvhttp::tls_identity {
  namespace {
    class request_peer_t final: public pending_peer_t, public std::enable_shared_from_this<request_peer_t> {
    public:
      explicit request_peer_t(request_t request):
          request(std::move(request)) {}

      void start(std::chrono::steady_clock::time_point deadline, std::function<void(pending_peer_end_e)> on_end) override {
        {
          std::lock_guard lock(mutex);
          this->deadline = deadline;
          this->on_end = std::move(on_end);
        }
        request->watch(std::chrono::ceil<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now()), [weak = weak_from_this()](bool expired) {
          if (auto self = weak.lock()) {
            self->end(expired ? pending_peer_end_e::expired : pending_peer_end_e::disconnected);
          }
        });
      }

      void prepare(std::function<void(bool)> on_ready) override {
        std::function<void(pending_peer_end_e)> ended;
        auto reason = pending_peer_end_e::disconnected;
        bool ready = false;
        {
          std::lock_guard lock(mutex);
          if (!stopped && !claimed) {
            if (std::chrono::steady_clock::now() >= deadline) {
              reason = pending_peer_end_e::expired;
              ended = end_locked();
            } else if (!request->connected()) {
              ended = end_locked();
            } else {
              ready = true;
            }
          }
        }
        if (ended) ended(reason);
        on_ready(ready);
      }

      bool connected() override {
        std::lock_guard lock(mutex);
        if (stopped || claimed || std::chrono::steady_clock::now() >= deadline || !request->connected()) return false;
        claimed = true;
        return true;
      }

      void stop() override {
        std::lock_guard lock(mutex);
        end_locked();
      }

    private:
      void end(pending_peer_end_e reason) {
        std::function<void(pending_peer_end_e)> ended;
        {
          std::lock_guard lock(mutex);
          if (claimed) return;
          ended = end_locked();
        }
        if (ended) ended(reason);
      }

      // Invoked after unlocking so the callback cannot invert the admission/transport lock order.
      std::function<void(pending_peer_end_e)> end_locked() {
        if (stopped) return {};
        stopped = true;
        return std::move(on_end);
      }

      request_t request;
      std::function<void(pending_peer_end_e)> on_end;
      std::chrono::steady_clock::time_point deadline;
      std::mutex mutex;
      bool stopped = false;
      bool claimed = false;
    };
  }  // namespace

  std::optional<std::string> exact_certificate_identity(const crypto::x509_t &certificate) {
    if (!certificate) {
      return std::nullopt;
    }
    const auto encoded_length = i2d_X509(certificate.get(), nullptr);
    if (encoded_length <= 0 || static_cast<std::size_t>(encoded_length) > pairing_policy::max_paired_certificate_length) {
      return std::nullopt;
    }
    std::string identity(static_cast<std::size_t>(encoded_length), '\0');
    auto *cursor = reinterpret_cast<unsigned char *>(identity.data());
    if (i2d_X509(certificate.get(), &cursor) != encoded_length) {
      return std::nullopt;
    }
    return identity;
  }

  bool build_paired_client_records(
    std::span<const client_record_view_t> clients,
    std::vector<std::string> &certificate_identities,
    std::vector<pairing_policy::paired_client_record_view_t> &records,
    std::vector<crypto::x509_t> *parsed_certificates
  ) {
    certificate_identities.clear();
    records.clear();
    if (clients.size() > pairing_policy::max_paired_clients) {
      return false;
    }
    certificate_identities.reserve(clients.size());
    records.reserve(clients.size());
    if (parsed_certificates) {
      parsed_certificates->clear();
      parsed_certificates->reserve(clients.size());
    }
    for (const auto &client : clients) {
      if (client.name.size() > pairing_policy::max_paired_client_name_length || client.certificate.empty() || client.certificate.size() > pairing_policy::max_paired_certificate_length) {
        return false;
      }
      auto certificate = crypto::x509(client.certificate);
      auto identity = exact_certificate_identity(certificate);
      if (!identity) {
        return false;
      }
      certificate_identities.emplace_back(std::move(*identity));
      records.push_back({client.uuid, certificate_identities.back(), client.enabled});
      if (parsed_certificates) {
        parsed_certificates->emplace_back(std::move(certificate));
      }
    }
    return pairing_policy::paired_client_state_valid(records);
  }

  bool client_enabled(std::span<const client_record_view_t> clients, std::string_view uuid) {
    if (!pairing_policy::valid_paired_client_uuid(uuid) || clients.size() > pairing_policy::max_paired_clients) {
      return false;
    }
    const client_record_view_t *match = nullptr;
    std::unordered_set<std::string_view> seen_uuids;
    seen_uuids.reserve(clients.size());
    for (const auto &client : clients) {
      if (!pairing_policy::valid_paired_client_uuid(client.uuid) || client.name.size() > pairing_policy::max_paired_client_name_length || client.certificate.empty() || client.certificate.size() > pairing_policy::max_paired_certificate_length || !seen_uuids.insert(client.uuid).second) {
        return false;
      }
      if (client.uuid == uuid) {
        match = &client;
      }
    }
    return match && match->enabled;
  }

  authentication_result_t store_t::authenticate(
    const request_t &request,
    crypto::cert_chain_t &chain,
    std::span<const client_record_view_t> clients
  ) {
    const auto *der = request ? reinterpret_cast<const unsigned char *>(request->peer_certificate.data()) : nullptr;
    crypto::x509_t certificate {der ? d2i_X509(nullptr, &der, static_cast<long>(request->peer_certificate.size())) : nullptr};
    reset(request);
    if (!request || !certificate) {
      return {{}, "No client certificate available"};
    }
    if (const auto error = chain.verify(certificate.get())) {
      return {{}, error};
    }
    const auto presented = exact_certificate_identity(certificate);
    std::vector<std::string> identities;
    std::vector<pairing_policy::paired_client_record_view_t> records;
    if (!presented || !build_paired_client_records(clients, identities, records)) {
      return {{}, "Pairing state is invalid or ambiguous"};
    }
    const auto resolution = pairing_policy::resolve_paired_client(records, *presented);
    if (resolution.status != pairing_policy::paired_client_resolution_e::authorized) {
      return {{}, "Client certificate is not one exact enabled pairing record"};
    }
    const auto &client = clients[resolution.index];
    identity_t identity {std::string(client.uuid), std::string(client.name), client.allow_sleep, client.allow_clipboard, client.allow_windows, client.allow_admin};
    auto authority = std::make_shared<authority_t>(identity, client.certificate, *presented);
    {
      std::lock_guard lock(mutex);
      std::erase_if(authorities, [](const auto &entry) {
        return entry.expired();
      });
      authorities.emplace_back(authority);
      request->set_connection_context(authority);
    }
    return {std::move(identity), nullptr};
  }

  std::optional<identity_t> store_t::resolve(const request_t &request, std::span<const client_record_view_t> clients) {
    if (!request) {
      return std::nullopt;
    }
    auto authority = std::static_pointer_cast<authority_t>(request->get_connection_context());
    if (!authority || !authority->authorized.load(std::memory_order_acquire)) {
      return std::nullopt;
    }
    if (!client_enabled(clients, authority->identity.uuid)) {
      authority->authorized.store(false, std::memory_order_release);
      return std::nullopt;
    }
    const auto client = std::find_if(clients.begin(), clients.end(), [&](const auto &record) {
      return record.uuid == authority->identity.uuid;
    });
    if (client->certificate != authority->certificate) {
      auto certificate = crypto::x509(client->certificate);
      const auto identity = exact_certificate_identity(certificate);
      if (!identity || *identity != authority->certificate_identity) {
        authority->authorized.store(false, std::memory_order_release);
        return std::nullopt;
      }
    }
    return identity_t {authority->identity.uuid, std::string(client->name), client->allow_sleep, client->allow_clipboard, client->allow_windows, client->allow_admin};
  }

  pending_peer_factory_t store_t::pending_peer(const request_t &request) {
    if (!request) return {};
    auto authority = std::static_pointer_cast<authority_t>(request->get_connection_context());
    if (!authority || !authority->authorized.load(std::memory_order_acquire)) return {};
    return [request]() -> std::shared_ptr<pending_peer_t> {
      return std::make_shared<request_peer_t>(request);
    };
  }

  void store_t::reset(const request_t &request) {
    if (request) {
      if (auto previous = std::static_pointer_cast<authority_t>(request->get_connection_context())) {
        previous->authorized.store(false, std::memory_order_release);
      }
      request->set_connection_context({});
    }
  }

  void store_t::revoke(std::string_view uuid) {
    std::lock_guard lock(mutex);
    std::erase_if(authorities, [&](const auto &entry) {
      if (auto authority = entry.lock()) {
        if (authority->identity.uuid != uuid) {
          return false;
        }
        authority->authorized.store(false, std::memory_order_release);
      }
      return true;
    });
  }

  void store_t::clear() {
    std::lock_guard lock(mutex);
    for (const auto &entry : authorities) {
      if (auto authority = entry.lock()) {
        authority->authorized.store(false, std::memory_order_release);
      }
    }
    authorities.clear();
  }

}  // namespace nvhttp::tls_identity
