# JNA resolves native interfaces by name. Preserve generated bindings as well as
# JNA's reflective entry points when a consuming application enables shrinking.
-keep class org.rasun.core.** { *; }
-keep class org.rasun.android.RasunAndroid { *; }
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
-keep class com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure {
    <fields>;
}
