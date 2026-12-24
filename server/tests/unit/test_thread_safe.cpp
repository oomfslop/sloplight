/**
 * @file tests/unit/test_thread_safe.cpp
 * @brief Test src/thread_safe.h
 */

#include "src/thread_safe.h"

#include <atomic>
#include <future>
#include <gtest/gtest.h>
#include <thread>

namespace {
  // A producer paused while constructing its payload models a descheduled
  // thread holding the queue/event mutex. Status polls must not wait for it.
  struct paused_payload_t {
    paused_payload_t() = default;

    paused_payload_t(std::promise<void> &entered, std::shared_future<void> resume) {
      entered.set_value();
      resume.wait();
    }
  };

  template<class Mailbox>
  void check_empty_polls_during_publish() {
    using namespace std::chrono_literals;
    Mailbox mailbox;
    std::promise<void> entered;
    auto entered_future = entered.get_future();
    std::promise<void> resume;
    auto resume_future = resume.get_future().share();
    std::thread producer {[&] {
      mailbox.raise(entered, resume_future);
    }};
    const auto producer_status = entered_future.wait_for(2s);
    auto observer = std::async(std::launch::async, [&] {
      const bool running = mailbox.running();
      const bool ready = mailbox.peek();
      const bool popped = static_cast<bool>(mailbox.pop(0ms));
      return running && !ready && !popped;
    });
    const auto observer_status = observer.wait_for(1s);
    // Always release and join, including when the regression blocks the poll.
    resume.set_value();
    producer.join();
    EXPECT_EQ(producer_status, std::future_status::ready);
    EXPECT_EQ(observer_status, std::future_status::ready);
    if (observer_status == std::future_status::ready) {
      EXPECT_TRUE(observer.get());
      EXPECT_TRUE(mailbox.peek());
      EXPECT_TRUE(mailbox.pop(0ms));
      EXPECT_FALSE(mailbox.peek());
    }
  }

  template<class Mailbox>
  void check_ready_polls_during_publish() {
    using namespace std::chrono_literals;
    Mailbox mailbox;
    mailbox.raise();
    std::promise<void> entered;
    auto entered_future = entered.get_future();
    std::promise<void> resume;
    auto resume_future = resume.get_future().share();
    std::thread producer {[&] {
      mailbox.raise(entered, resume_future);
    }};
    const auto producer_status = entered_future.wait_for(2s);
    auto observer = std::async(std::launch::async, [&] {
      return mailbox.peek() && !mailbox.pop(0ms);
    });
    const auto observer_status = observer.wait_for(1s);
    // Always release and join, including when the regression blocks the poll.
    resume.set_value();
    producer.join();
    EXPECT_EQ(producer_status, std::future_status::ready);
    EXPECT_EQ(observer_status, std::future_status::ready);
    if (observer_status == std::future_status::ready) {
      EXPECT_TRUE(observer.get());
    }
  }
}  // namespace

TEST(ThreadSafeEventTests, EmptyCapturePollsDoNotWaitForPayloadConstruction) {
  check_empty_polls_during_publish<safe::event_t<paused_payload_t>>();
}

TEST(ThreadSafeEventTests, ReadyCapturePollsDoNotWaitForPayloadConstruction) {
  check_ready_polls_during_publish<safe::event_t<paused_payload_t>>();
}

TEST(MailRegistryTests, EventLookupReplacesExpiredPost) {
  constexpr auto id = "stale_event";
  auto mail = std::make_shared<safe::mail_raw_t>();
  auto original = mail->event<bool>(id);
  std::weak_ptr<void> stale = original;

  original.reset();
  ASSERT_TRUE(stale.expired());
  mail->id_to_post.emplace(id, stale);

  auto replacement = mail->event<bool>(id);

  ASSERT_NE(replacement, nullptr);
  EXPECT_FALSE(std::weak_ptr<void> {replacement}.expired());
}

TEST(ThreadSafeEventTests, PeekAndRunningTrackPublishedEventState) {
  safe::event_t<int> event;
  EXPECT_TRUE(event.running());
  EXPECT_FALSE(event.peek());

  event.raise(7);
  EXPECT_TRUE(event.peek());
  ASSERT_EQ(event.pop(), 7);
  EXPECT_FALSE(event.peek());

  event.stop();
  EXPECT_FALSE(event.running());
  EXPECT_FALSE(event.peek());
}

TEST(ThreadSafeEventTests, ConcurrentRaiseAndStopRemainConsistent) {
  safe::event_t<int> event;
  std::atomic<bool> start {false};

  std::thread producer {[&] {
    while (!start.load(std::memory_order_acquire)) {
      std::this_thread::yield();
    }
    for (int value = 0; value < 1000; ++value) {
      event.raise(value);
    }
  }};
  std::thread observer {[&] {
    start.store(true, std::memory_order_release);
    while (event.running()) {
      static_cast<void>(event.peek());
    }
  }};

  producer.join();
  event.stop();
  observer.join();

  EXPECT_FALSE(event.running());
  EXPECT_FALSE(event.peek());
}

TEST(ThreadSafeEventTests, NonblockingDrainCannotWaitAfterAnotherConsumerWins) {
  using namespace std::chrono_literals;

  safe::event_t<int> event;
  event.raise(7);
  ASSERT_TRUE(event.peek());

  std::thread consumer {[&] {
    EXPECT_EQ(event.pop(), 7);
  }};
  consumer.join();

  const auto drain_started = std::chrono::steady_clock::now();
  EXPECT_FALSE(event.pop(0ms));
  EXPECT_LT(std::chrono::steady_clock::now() - drain_started, 50ms);
}

TEST(ThreadSafeEventTests, StopAndResetAllowReuse) {
  using namespace std::chrono_literals;
  safe::event_t<int> event;
  event.raise(1);
  event.stop();
  EXPECT_FALSE(event.peek());
  EXPECT_FALSE(event.pop(0ms));
  EXPECT_FALSE(event.view(0ms));
  event.raise(2);
  event.reset();
  EXPECT_TRUE(event.running());
  EXPECT_FALSE(event.peek());
  event.raise(3);
  EXPECT_EQ(event.view(0ms), 3);
  EXPECT_TRUE(event.peek());
  EXPECT_EQ(event.pop(0ms), 3);
  EXPECT_FALSE(event.peek());
}

TEST(ThreadSafeEventTests, SignalAndPointerPayloadsPublishTheirActualReadiness) {
  using namespace std::chrono_literals;
  safe::event_t<bool> signal;
  signal.raise(false);
  EXPECT_FALSE(signal.peek());
  EXPECT_FALSE(signal.pop(0ms));
  signal.raise(true);
  EXPECT_TRUE(signal.peek());
  EXPECT_TRUE(signal.pop(0ms));
  EXPECT_FALSE(signal.peek());

  safe::event_t<int *> event;
  int value = 7;
  event.raise(nullptr);
  EXPECT_FALSE(event.peek());
  event.raise(&value);
  EXPECT_TRUE(event.peek());
  EXPECT_EQ(event.pop(0ms), &value);
  EXPECT_FALSE(event.peek());
}
