idf_component_register(SRCS "main.c" "usb.c" "session.c" "radio.c" "network.c" "diagnostics.c" "fault.c" "schedule.c" "performance.c" "bridge.c" INCLUDE_DIRS ".")

# Class 07 is served by TinyUSB's printer driver. esp_tinyusb has no Kconfig for it.
set(printer_defs
    CFG_TUD_PRINTER=1
    CFG_TUD_PRINTER_RX_BUFSIZE=8192
    CFG_TUD_PRINTER_TX_BUFSIZE=8192
    CFG_TUD_PRINTER_RX_EPSIZE=64
    # IN staging size, independent of the 64-byte FS endpoint descriptor.
    # TinyUSB splits this into up to 32 packets and terminates bursts with a ZLP.
    CFG_TUD_PRINTER_TX_EPSIZE=2048
)
foreach(name IN ITEMS espressif__tinyusb espressif__esp_tinyusb)
    idf_component_get_property(lib ${name} COMPONENT_LIB)
    target_compile_definitions(${lib} PRIVATE ${printer_defs})
endforeach()
target_compile_definitions(${COMPONENT_LIB} PRIVATE ${printer_defs})
target_compile_definitions(${COMPONENT_LIB} PRIVATE BRIDGE_VERSION="${PROJECT_VER}")

# Track the actual printer endpoint completion length. The stock application
# callback has no length parameter. Keep the pinned TinyUSB sources unmodified.
target_link_options(${COMPONENT_LIB} INTERFACE "-Wl,--wrap=printerd_xfer_cb" "-Wl,--wrap=usbd_edpt_xfer_fifo")
