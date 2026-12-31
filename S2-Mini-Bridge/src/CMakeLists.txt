idf_component_register(SRCS "main.c" "usb.c" "session.c" "radio.c" "network.c" "diagnostics.c" "fault.c" "schedule.c" "performance.c" "bridge.c" "public.c" INCLUDE_DIRS ".")

# Class 07 is served by TinyUSB's printer driver. esp_tinyusb has no Kconfig for it.
set(printer_defs
    CFG_TUD_PRINTER=1
    CFG_TUD_PRINTER_RX_BUFSIZE=8192
    CFG_TUD_PRINTER_TX_BUFSIZE=8192
    # DWC2 slave FIFO batch limits applied by the submission wrapper.
    # Both full-speed endpoints keep their 64-byte packet size.
    CFG_TUD_PRINTER_RX_EPSIZE=512
    CFG_TUD_PRINTER_TX_EPSIZE=2048
)
foreach(name IN ITEMS espressif__tinyusb espressif__esp_tinyusb)
    idf_component_get_property(lib ${name} COMPONENT_LIB)
    target_compile_definitions(${lib} PRIVATE ${printer_defs})
endforeach()
target_compile_definitions(${COMPONENT_LIB} PRIVATE ${printer_defs})
target_compile_definitions(${COMPONENT_LIB} PRIVATE BRIDGE_VERSION="${PROJECT_VER}")

# Bound FIFO submissions and track actual IN completion lengths without
# modifying the pinned TinyUSB sources.
target_link_options(${COMPONENT_LIB} INTERFACE "-Wl,--wrap=printerd_xfer_cb" "-Wl,--wrap=usbd_edpt_xfer_fifo")

# Only the WebSocket component calls our connect hook. Its TLS transport
# and all other components still use ESP-IDF's original connection code.
idf_component_get_property(ws_client espressif__esp_websocket_client COMPONENT_LIB)
target_compile_definitions(${ws_client} PRIVATE esp_transport_connect=tautog_wss_connect)
