#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <linux/usb/ch9.h>
#include <linux/usb/raw_gadget.h>

static uint32_t caps_bits(struct usb_raw_ep_caps c) {
    uint32_t v = 0;
    memcpy(&v, &c, sizeof(v));
    return v;
}

int main(void) {
    printf("sizeof(usb_raw_init)          = %zu\n", sizeof(struct usb_raw_init));
    printf("  offset driver_name          = %zu\n", offsetof(struct usb_raw_init, driver_name));
    printf("  offset device_name          = %zu\n", offsetof(struct usb_raw_init, device_name));
    printf("  offset speed                = %zu\n", offsetof(struct usb_raw_init, speed));
    printf("sizeof(usb_raw_event)         = %zu\n", sizeof(struct usb_raw_event));
    printf("  offset type                 = %zu\n", offsetof(struct usb_raw_event, type));
    printf("  offset length               = %zu\n", offsetof(struct usb_raw_event, length));
    printf("  offset data                 = %zu\n", offsetof(struct usb_raw_event, data));
    printf("sizeof(usb_raw_ep_io)         = %zu\n", sizeof(struct usb_raw_ep_io));
    printf("  offset ep                   = %zu\n", offsetof(struct usb_raw_ep_io, ep));
    printf("  offset flags                = %zu\n", offsetof(struct usb_raw_ep_io, flags));
    printf("  offset length               = %zu\n", offsetof(struct usb_raw_ep_io, length));
    printf("  offset data                 = %zu\n", offsetof(struct usb_raw_ep_io, data));
    printf("sizeof(usb_raw_ep_caps)       = %zu\n", sizeof(struct usb_raw_ep_caps));
    printf("  bit type_control            = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .type_control = 1 }));
    printf("  bit type_iso                = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .type_iso = 1 }));
    printf("  bit type_bulk               = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .type_bulk = 1 }));
    printf("  bit type_int                = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .type_int = 1 }));
    printf("  bit dir_in                  = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .dir_in = 1 }));
    printf("  bit dir_out                 = 0x%x\n", caps_bits((struct usb_raw_ep_caps){ .dir_out = 1 }));
    printf("sizeof(usb_raw_ep_limits)     = %zu\n", sizeof(struct usb_raw_ep_limits));
    printf("  offset maxpacket_limit      = %zu\n", offsetof(struct usb_raw_ep_limits, maxpacket_limit));
    printf("  offset max_streams          = %zu\n", offsetof(struct usb_raw_ep_limits, max_streams));
    printf("  offset reserved             = %zu\n", offsetof(struct usb_raw_ep_limits, reserved));
    printf("sizeof(usb_raw_ep_info)       = %zu\n", sizeof(struct usb_raw_ep_info));
    printf("  offset name                 = %zu\n", offsetof(struct usb_raw_ep_info, name));
    printf("  offset addr                 = %zu\n", offsetof(struct usb_raw_ep_info, addr));
    printf("  offset caps                 = %zu\n", offsetof(struct usb_raw_ep_info, caps));
    printf("  offset limits               = %zu\n", offsetof(struct usb_raw_ep_info, limits));
    printf("sizeof(usb_raw_eps_info)      = %zu\n", sizeof(struct usb_raw_eps_info));
    printf("sizeof(usb_endpoint_desc)     = %zu\n", sizeof(struct usb_endpoint_descriptor));
    printf("USB_RAW_EPS_NUM_MAX           = %u\n", (unsigned)USB_RAW_EPS_NUM_MAX);
    printf("USB_RAW_EP_NAME_MAX           = %u\n", (unsigned)USB_RAW_EP_NAME_MAX);
    printf("USB_RAW_EP_ADDR_ANY           = 0x%x\n", (unsigned)USB_RAW_EP_ADDR_ANY);
    printf("USB_RAW_IOCTL_INIT            = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_INIT);
    printf("USB_RAW_IOCTL_RUN             = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_RUN);
    printf("USB_RAW_IOCTL_EVENT_FETCH     = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EVENT_FETCH);
    printf("USB_RAW_IOCTL_EP0_WRITE       = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP0_WRITE);
    printf("USB_RAW_IOCTL_EP0_READ        = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP0_READ);
    printf("USB_RAW_IOCTL_EP_ENABLE       = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_ENABLE);
    printf("USB_RAW_IOCTL_EP_DISABLE      = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_DISABLE);
    printf("USB_RAW_IOCTL_EP_READ         = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_READ);
    printf("USB_RAW_IOCTL_EP_WRITE        = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_WRITE);
    printf("USB_RAW_IOCTL_CONFIGURE       = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_CONFIGURE);
    printf("USB_RAW_IOCTL_VBUS_DRAW       = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_VBUS_DRAW);
    printf("USB_RAW_IOCTL_EPS_INFO        = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EPS_INFO);
    printf("USB_RAW_IOCTL_EP0_STALL       = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP0_STALL);
    printf("USB_RAW_IOCTL_EP_SET_HALT     = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_SET_HALT);
    printf("USB_RAW_IOCTL_EP_CLEAR_HALT   = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_CLEAR_HALT);
    printf("USB_RAW_IOCTL_EP_SET_WEDGE    = 0x%lx\n", (unsigned long)USB_RAW_IOCTL_EP_SET_WEDGE);
    return 0;
}
