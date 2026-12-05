plugins { id("com.android.library") }
android { namespace="nl.tader.bridge"; compileSdk=36
 defaultConfig { minSdk=27;  }
 compileOptions { sourceCompatibility=JavaVersion.VERSION_17; targetCompatibility=JavaVersion.VERSION_17 }
 ndkVersion="28.2.13676358"; defaultConfig { ndk { abiFilters += listOf("arm64-v8a", "x86_64") } }; externalNativeBuild { cmake { path=file("src/main/cpp/CMakeLists.txt") } }
}
dependencies {  }
