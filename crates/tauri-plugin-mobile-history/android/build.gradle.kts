plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}
android {
    namespace = "net.missart.artterm.history"
    compileSdk = 35
    defaultConfig { minSdk = 24 }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
}
dependencies {
    implementation(project(":tauri-android"))
    // Keep the APK on one patched Jackson line for Tauri and its plugins.
    implementation(platform("com.fasterxml.jackson:jackson-bom:2.21.9"))
    implementation("androidx.appcompat:appcompat:1.6.0")
    implementation("androidx.core:core:1.13.1")
}
