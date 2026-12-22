pluginManagement {
    repositories {
        google()
        mavenCentral {
            providers.gradleProperty("coucou.mavenCentralMirror").orNull?.let { setUrl(it) }
        }
        gradlePluginPortal()
    }
}
plugins {
    id("org.gradle.toolchains.foojay-resolver-convention") version "0.10.0"
}
dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral {
            providers.gradleProperty("coucou.mavenCentralMirror").orNull?.let { setUrl(it) }
        }
    }
}
rootProject.name = "coucou-android"
include(":app")
