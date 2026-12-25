plugins {
    kotlin("jvm") version "2.2.0"
    application
}

repositories { mavenCentral() }

dependencies { implementation("com.zalthar:libnyq") }

application { mainClass = "ChatKt" }

tasks.named<JavaExec>("run") { standardInput = System.`in` }
