# Pocket Office — Core

Rust storage, synchronization and formula engine, plus its Android JNI bridge.

Part of [Pocket Office](https://github.com/tader/pocket-office-launcher), an experimental Psion/EPOC-inspired office environment for Android 8.1 and later.

## Checkout and build

Clone the required repositories beside this one, keeping their names:

```sh
git clone https://github.com/tader/pocket-office-core.git
cd pocket-office-core/android
./gradlew :bridge:assembleDebug
```

Requires JDK 17, Android SDK 36 and the checked-in Gradle wrapper. Set `ANDROID_HOME` or an untracked `android/local.properties`. Native builds also require Rust with `aarch64-linux-android` and `x86_64-linux-android` targets, NDK 28.2.13676358 and CMake 3.22.1.

Run native tests with `cargo test --locked --manifest-path native/core/Cargo.toml`. The bridge locates the Rust core within this repository.


Local configuration, credentials, device data, screenshots and build outputs are excluded. This is a source snapshot of work in progress.

## CI and release delivery

GitHub Actions checks every branch and pull request. Release Please manages versioned releases and artifact delivery. See [CI/CD, dependency pins, signing, and server images](https://github.com/tader/pocket-office-launcher/blob/main/docs/ci-cd.md).
