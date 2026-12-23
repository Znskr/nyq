plugins {
    kotlin("jvm") version "2.2.0"
    `java-library`
    `maven-publish`
}

group = "com.zalthar"
version = "0.0.3"

repositories { mavenCentral() }

dependencies {
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
    api("org.json:json:20250517")
    implementation("net.java.dev.jna:jna:5.17.0")
    testImplementation(kotlin("test"))
}

kotlin { compilerOptions { jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_11 } }
java {
    sourceCompatibility = JavaVersion.VERSION_11
    targetCompatibility = JavaVersion.VERSION_11
}

publishing { publications { create<MavenPublication>("maven") { from(components["java"]) } } }

tasks.test {
    useJUnitPlatform()
    // Where libnyq_ffi was built. test.sh also sets NYQ_BASE_URL.
    systemProperty("jna.library.path", System.getenv("NYQ_LIB_DIR") ?: "")
}
